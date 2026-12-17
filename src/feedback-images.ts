export const MAX_FEEDBACK_IMAGES = 5;
export const MAX_FEEDBACK_IMAGE_BYTES = 1024 * 1024;
export const MAX_FEEDBACK_TOTAL_IMAGE_BYTES = 4 * 1024 * 1024;
export const TARGET_FEEDBACK_IMAGE_BYTES = 350 * 1024;
export const MAX_FEEDBACK_IMAGE_EDGE = 1600;

export const ALLOWED_FEEDBACK_IMAGE_MIMES: Record<string, true> = {
  "image/png": true,
  "image/jpeg": true,
  "image/webp": true,
};

export interface PreparedFeedbackImage {
  name: string;
  mimeType: "image/png" | "image/jpeg" | "image/webp";
  size: number;
  blob: Blob;
}

export interface FeedbackSlotPlan {
  acceptedCount: number;
  overflowed: boolean;
}

export function normalizeFeedbackMime(raw: string): string {
  const lower = (raw || "").trim().toLowerCase();
  if (lower === "image/jpg") return "image/jpeg";
  return lower;
}

export function planFeedbackImageSlots(
  currentCount: number,
  incomingCount: number,
  maxCount = MAX_FEEDBACK_IMAGES
): FeedbackSlotPlan {
  const safeCurrent = Math.max(0, Math.min(currentCount, maxCount));
  const safeIncoming = Math.max(0, incomingCount);
  const remaining = Math.max(0, maxCount - safeCurrent);
  const acceptedCount = Math.min(remaining, safeIncoming);
  return {
    acceptedCount,
    overflowed: safeIncoming > remaining,
  };
}

export function reorderItems<T>(items: readonly T[], fromIndex: number, toIndex: number): T[] {
  if (
    fromIndex === toIndex ||
    fromIndex < 0 ||
    toIndex < 0 ||
    fromIndex >= items.length ||
    toIndex >= items.length
  ) {
    return items.slice();
  }
  const next = items.slice();
  const [moved] = next.splice(fromIndex, 1);
  next.splice(toIndex, 0, moved);
  return next;
}

function isLikelyImageFile(file: File): boolean {
  const mime = normalizeFeedbackMime(file.type);
  if (mime.startsWith("image/")) return true;
  return /\.(png|jpe?g|webp|bmp|gif|tiff?)$/i.test(file.name || "");
}

/**
 * 兼容 WebView2 / WKWebView / 浏览器与合成剪贴板事件：
 * 优先读取 clipboardData.items，仅在 items 未产出图片时回退到 clipboardData.files；
 * 避免 Chromium / WebView2 中 items[i].getAsFile() 实时生成不同 lastModified 导致单次粘贴出两张重复图。
 */
export function extractClipboardImageFiles(clipboardData: DataTransfer | null | undefined): File[] {
  if (!clipboardData) return [];
  const files: File[] = [];
  const seen = new Set<string>();
  const pushUnique = (file: File | null | undefined) => {
    if (!file || !isLikelyImageFile(file)) return;
    const key = `${file.name}:${file.size}:${normalizeFeedbackMime(file.type)}`;
    if (seen.has(key)) return;
    seen.add(key);
    files.push(file);
  };

  if (clipboardData.items) {
    for (let i = 0; i < clipboardData.items.length; i += 1) {
      const item = clipboardData.items[i];
      if (item && item.kind === "file" && (!item.type || item.type.toLowerCase().startsWith("image/"))) {
        pushUnique(item.getAsFile());
      }
    }
  }
  if (files.length === 0 && clipboardData.files) {
    for (let i = 0; i < clipboardData.files.length; i += 1) {
      pushUnique(clipboardData.files[i]);
    }
  }
  return files;
}

function extensionForMime(mime: "image/png" | "image/jpeg" | "image/webp"): string {
  if (mime === "image/jpeg") return "jpg";
  if (mime === "image/webp") return "webp";
  return "png";
}

function replaceFilenameExtension(
  rawName: string,
  fallbackIndex: number,
  mime: "image/png" | "image/jpeg" | "image/webp"
): string {
  const ext = extensionForMime(mime);
  const cleaned = (rawName || "").trim();
  if (!cleaned) {
    return `screenshot-${fallbackIndex}.${ext}`;
  }
  const dot = cleaned.lastIndexOf(".");
  if (dot > 0 && dot < cleaned.length - 1) {
    return `${cleaned.slice(0, dot)}.${ext}`;
  }
  return `${cleaned}.${ext}`;
}

interface DecodedImageSource {
  width: number;
  height: number;
  drawTo(ctx: CanvasRenderingContext2D, w: number, h: number): void;
  dispose(): void;
}

async function decodeImageForCanvas(blob: Blob): Promise<DecodedImageSource | null> {
  if (typeof createImageBitmap === "function") {
    try {
      const bitmap = await createImageBitmap(blob);
      return {
        width: bitmap.width,
        height: bitmap.height,
        drawTo(ctx, w, h) {
          ctx.drawImage(bitmap, 0, 0, w, h);
        },
        dispose() {
          try {
            bitmap.close();
          } catch {
            // 忽略关闭异常
          }
        },
      };
    } catch {
      // 回退到 HTMLImageElement
    }
  }

  if (typeof Image === "undefined" || typeof URL === "undefined" || !URL.createObjectURL) {
    return null;
  }

  return new Promise<DecodedImageSource | null>((resolve) => {
    const url = URL.createObjectURL(blob);
    const img = new Image();
    img.onload = () => {
      resolve({
        width: img.naturalWidth || img.width,
        height: img.naturalHeight || img.height,
        drawTo(ctx, w, h) {
          ctx.drawImage(img, 0, 0, w, h);
        },
        dispose() {
          URL.revokeObjectURL(url);
        },
      });
    };
    img.onerror = () => {
      URL.revokeObjectURL(url);
      resolve(null);
    };
    img.src = url;
  });
}

function canvasToBlob(canvas: HTMLCanvasElement, mime: string, quality: number): Promise<Blob | null> {
  return new Promise((resolve) => {
    try {
      canvas.toBlob((blob) => resolve(blob), mime, quality);
    } catch {
      resolve(null);
    }
  });
}

async function encodeScaledImage(
  source: DecodedImageSource,
  maxEdge: number,
  quality: number
): Promise<{ blob: Blob; mimeType: "image/webp" | "image/jpeg" } | null> {
  if (typeof document === "undefined") return null;
  const maxDim = Math.max(source.width, source.height);
  if (maxDim <= 0) return null;
  const scale = maxDim > maxEdge ? maxEdge / maxDim : 1;
  const targetW = Math.max(1, Math.round(source.width * scale));
  const targetH = Math.max(1, Math.round(source.height * scale));

  const canvas = document.createElement("canvas");
  canvas.width = targetW;
  canvas.height = targetH;
  try {
    const ctx = canvas.getContext("2d");
    if (!ctx) return null;
    source.drawTo(ctx, targetW, targetH);

    const webp = await canvasToBlob(canvas, "image/webp", quality);
    if (webp && webp.type === "image/webp" && webp.size > 0) {
      return { blob: webp, mimeType: "image/webp" };
    }
    const jpeg = await canvasToBlob(canvas, "image/jpeg", quality);
    if (jpeg && jpeg.size > 0) {
      return { blob: jpeg, mimeType: "image/jpeg" };
    }
    return null;
  } finally {
    canvas.width = 0;
    canvas.height = 0;
  }
}

/**
 * 资源优化图片预处理：
 * - 小体积合法截图（PNG/JPEG/WebP 且 ≤ 350 KiB、边长 ≤ 1600px）原样保留，零画质损耗；
 * - 大尺寸 Retina/4K 截图或剪贴板 BMP 自动缩放到 ≤ 1600px 并转 WebP（不支持时降级 JPEG），
 *   通常可将 4 MB 截图压至 150~300 KiB，并绝不反向膨胀小图；
 * - 及时释放 ImageBitmap 与离屏 Canvas 避免客户端内存驻留。
 */
export async function prepareFeedbackImage(
  file: File,
  fallbackIndex: number
): Promise<PreparedFeedbackImage> {
  const originalMime = normalizeFeedbackMime(file.type);
  const originalAllowed = Boolean(ALLOWED_FEEDBACK_IMAGE_MIMES[originalMime]);

  if (!isLikelyImageFile(file)) {
    throw new Error("仅支持粘贴图片文件（PNG / JPEG / WebP）");
  }

  const decoded = await decodeImageForCanvas(file);
  if (!decoded) {
    if (originalAllowed && file.size > 0 && file.size <= MAX_FEEDBACK_IMAGE_BYTES) {
      const mime = originalMime as "image/png" | "image/jpeg" | "image/webp";
      return {
        name: replaceFilenameExtension(file.name, fallbackIndex, mime),
        mimeType: mime,
        size: file.size,
        blob: file,
      };
    }
    throw new Error("无法解析该图片，请重新截图后粘贴");
  }

  try {
    const maxDim = Math.max(decoded.width, decoded.height);
    if (
      originalAllowed &&
      file.size > 0 &&
      file.size <= TARGET_FEEDBACK_IMAGE_BYTES &&
      maxDim <= MAX_FEEDBACK_IMAGE_EDGE
    ) {
      const mime = originalMime as "image/png" | "image/jpeg" | "image/webp";
      return {
        name: replaceFilenameExtension(file.name, fallbackIndex, mime),
        mimeType: mime,
        size: file.size,
        blob: file,
      };
    }

    const attempts: Array<{ maxEdge: number; quality: number }> = [
      { maxEdge: MAX_FEEDBACK_IMAGE_EDGE, quality: 0.82 },
      { maxEdge: MAX_FEEDBACK_IMAGE_EDGE, quality: 0.72 },
      { maxEdge: 1280, quality: 0.7 },
      { maxEdge: 1024, quality: 0.62 },
    ];

    let bestEncoded: { blob: Blob; mimeType: "image/webp" | "image/jpeg" } | null = null;
    for (const step of attempts) {
      const candidate = await encodeScaledImage(decoded, step.maxEdge, step.quality);
      if (!candidate) break;
      if (!bestEncoded || candidate.blob.size < bestEncoded.blob.size) {
        bestEncoded = candidate;
      }
      if (candidate.blob.size <= MAX_FEEDBACK_IMAGE_BYTES) {
        break;
      }
    }

    // 若原图已合规且比压缩后更小，直接选用原图，避免反向膨胀。
    if (
      originalAllowed &&
      file.size > 0 &&
      file.size <= MAX_FEEDBACK_IMAGE_BYTES &&
      (!bestEncoded || file.size <= bestEncoded.blob.size)
    ) {
      const mime = originalMime as "image/png" | "image/jpeg" | "image/webp";
      return {
        name: replaceFilenameExtension(file.name, fallbackIndex, mime),
        mimeType: mime,
        size: file.size,
        blob: file,
      };
    }

    if (bestEncoded && bestEncoded.blob.size <= MAX_FEEDBACK_IMAGE_BYTES) {
      return {
        name: replaceFilenameExtension(file.name, fallbackIndex, bestEncoded.mimeType),
        mimeType: bestEncoded.mimeType,
        size: bestEncoded.blob.size,
        blob: bestEncoded.blob,
      };
    }

    throw new Error("图片压缩后仍超过 1 MB 上限，请裁剪后重新粘贴");
  } finally {
    decoded.dispose();
  }
}

export function blobToBase64(blob: Blob): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => {
      const dataUrl = String(reader.result ?? "");
      resolve(dataUrl.includes(",") ? dataUrl.split(",", 2)[1] : dataUrl);
    };
    reader.onerror = () => reject(new Error("读取图片内容失败"));
    reader.readAsDataURL(blob);
  });
}

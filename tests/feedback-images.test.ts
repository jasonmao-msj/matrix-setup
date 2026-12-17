import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  MAX_FEEDBACK_IMAGES,
  extractClipboardImageFiles,
  normalizeFeedbackMime,
  planFeedbackImageSlots,
  reorderItems,
} from "../src/feedback-images.ts";

test("planFeedbackImageSlots 仅在超过 5 张上限时触发超限标记并按剩余空位截断", () => {
  assert.deepEqual(planFeedbackImageSlots(0, 1), { acceptedCount: 1, overflowed: false });
  assert.deepEqual(planFeedbackImageSlots(4, 1), { acceptedCount: 1, overflowed: false });
  assert.deepEqual(planFeedbackImageSlots(5, 1), { acceptedCount: 0, overflowed: true });
  assert.deepEqual(planFeedbackImageSlots(3, 4), { acceptedCount: 2, overflowed: true });
  assert.deepEqual(planFeedbackImageSlots(0, MAX_FEEDBACK_IMAGES), {
    acceptedCount: MAX_FEEDBACK_IMAGES,
    overflowed: false,
  });
});

test("reorderItems 按拖拽或前移/后移目标位置重排且不修改原数组", () => {
  const src = ["a", "b", "c", "d"];
  assert.deepEqual(reorderItems(src, 0, 2), ["b", "c", "a", "d"]);
  assert.deepEqual(reorderItems(src, 3, 1), ["a", "d", "b", "c"]);
  assert.deepEqual(reorderItems(src, 1, 1), ["a", "b", "c", "d"]);
  assert.deepEqual(reorderItems(src, -1, 2), ["a", "b", "c", "d"]);
  assert.deepEqual(reorderItems(src, 1, 9), ["a", "b", "c", "d"]);
  assert.deepEqual(src, ["a", "b", "c", "d"]);
});

test("extractClipboardImageFiles 优先 items 并在 lastModified 漂移时不重复产出，无 items 时回退 files", () => {
  const itemPng = new File([new Uint8Array([1, 2, 3])], "image.png", {
    type: "image/png",
    lastModified: 1004,
  });
  // 模拟 Chromium/WebView2 中 clipboardData.files 快照与 items.getAsFile() 的 lastModified 差值
  const filesPng = new File([new Uint8Array([1, 2, 3])], "image.png", {
    type: "image/png",
    lastModified: 1000,
  });
  const txtFile = new File(["hello"], "note.txt", {
    type: "text/plain",
    lastModified: 1001,
  });
  const webpFile = new File([new Uint8Array([4, 5, 6])], "clip.webp", {
    type: "image/webp",
    lastModified: 1002,
  });

  const bothClipboard = {
    items: [
      { kind: "string", type: "text/plain", getAsFile: () => null },
      { kind: "file", type: "image/png", getAsFile: () => itemPng },
      { kind: "file", type: "text/plain", getAsFile: () => txtFile },
    ],
    files: [filesPng, txtFile],
  } as unknown as DataTransfer;

  assert.deepEqual(
    extractClipboardImageFiles(bothClipboard).map((f) => f.name),
    ["image.png"]
  );

  const filesOnlyClipboard = {
    items: [],
    files: [webpFile, txtFile],
  } as unknown as DataTransfer;
  assert.deepEqual(
    extractClipboardImageFiles(filesOnlyClipboard).map((f) => f.name),
    ["clip.webp"]
  );

  assert.deepEqual(extractClipboardImageFiles(null), []);
});

test("normalizeFeedbackMime 归一化 image/jpg 与空白大小写", () => {
  assert.equal(normalizeFeedbackMime(" IMAGE/JPG "), "image/jpeg");
  assert.equal(normalizeFeedbackMime("Image/PNG"), "image/png");
  assert.equal(normalizeFeedbackMime("image/webp"), "image/webp");
});

test("tauri.conf.json CSP 与 devCsp 的 img-src 均允许 blob: 以保证缩略图和原图正常渲染", () => {
  const conf = JSON.parse(
    readFileSync(new URL("../src-tauri/tauri.conf.json", import.meta.url), "utf8")
  ) as {
    app?: { security?: { csp?: string; devCsp?: string } };
  };
  for (const field of ["csp", "devCsp"] as const) {
    const policy = conf.app?.security?.[field] ?? "";
    const imgDirective = policy
      .split(";")
      .map((part) => part.trim())
      .find((part) => part.startsWith("img-src "));
    assert.ok(imgDirective, `${field} 缺少 img-src 指令`);
    const tokens = imgDirective.split(/\s+/);
    assert.ok(tokens.includes("blob:"), `${field} 的 img-src 必须包含 blob:，否则 WebView 会拦截 URL.createObjectURL 预览图`);
    assert.ok(tokens.includes("data:"), `${field} 的 img-src 必须保留 data:`);
    assert.ok(tokens.includes("'self'"), `${field} 的 img-src 必须保留 'self'`);
  }
});

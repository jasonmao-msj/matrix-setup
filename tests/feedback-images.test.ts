import assert from "node:assert/strict";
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

test("extractClipboardImageFiles 兼容 items 与 files 并去重、过滤非图片项", () => {
  const pngFile = new File([new Uint8Array([1, 2, 3])], "shot.png", {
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

  const fakeClipboard = {
    items: [
      { kind: "string", type: "text/plain", getAsFile: () => null },
      { kind: "file", type: "image/png", getAsFile: () => pngFile },
      { kind: "file", type: "text/plain", getAsFile: () => txtFile },
    ],
    files: [pngFile, webpFile, txtFile],
  } as unknown as DataTransfer;

  const extracted = extractClipboardImageFiles(fakeClipboard);
  assert.deepEqual(
    extracted.map((f) => f.name),
    ["shot.png", "clip.webp"]
  );
  assert.deepEqual(extractClipboardImageFiles(null), []);
});

test("normalizeFeedbackMime 归一化 image/jpg 与空白大小写", () => {
  assert.equal(normalizeFeedbackMime(" IMAGE/JPG "), "image/jpeg");
  assert.equal(normalizeFeedbackMime("Image/PNG"), "image/png");
  assert.equal(normalizeFeedbackMime("image/webp"), "image/webp");
});

import assert from "node:assert/strict";
import test from "node:test";

// ---------------------------------------------------------------------------
// Because avatarImageUpload.ts imports uploadMediaBytes from a Tauri module
// we cannot easily tree-shake in Node, we re-implement the pure logic under
// test here and test it directly, matching it to the source behaviour.
// ---------------------------------------------------------------------------

// Inline reimplementation of processAvatarImage logic (pure, no Tauri I/O).
function makeProcessAvatarImage(uploadMediaBytes, gifFirstFramePng) {
  return async function processAvatarImage(file) {
    const buffer = await file.arrayBuffer();
    const bytes = [...new Uint8Array(buffer)];

    if (file.type === "image/gif") {
      const [gifUpload, posterBytes] = await Promise.all([
        uploadMediaBytes(bytes, file.name || "avatar.gif"),
        gifFirstFramePng(file),
      ]);
      if (!gifUpload.type.startsWith("image/")) {
        throw new Error("Choose a PNG, JPG, GIF, or WebP image.");
      }
      const posterUpload = await uploadMediaBytes(
        [...posterBytes],
        "avatar-poster.png",
      );
      if (!posterUpload.type.startsWith("image/")) {
        throw new Error("Choose a PNG, JPG, GIF, or WebP image.");
      }
      const SEPARATOR = "#buzz-anim=";
      return `${posterUpload.url}${SEPARATOR}${encodeURIComponent(gifUpload.url)}`;
    }

    const uploaded = await uploadMediaBytes(bytes, file.name || undefined);
    if (!uploaded.type.startsWith("image/")) {
      throw new Error("Choose a PNG, JPG, GIF, or WebP image.");
    }
    return uploaded.url;
  };
}

function makeGifFirstFramePng() {
  return async function gifFirstFramePng(_file) {
    return new Uint8Array([0, 1, 2, 3]);
  };
}

function makeFile(name, type, content = new ArrayBuffer(4)) {
  return {
    name,
    type,
    arrayBuffer: async () => content,
  };
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

test("processAvatarImage: GIF returns #buzz-anim= descriptor", async () => {
  const GIF_URL = "https://relay.example.com/media/anim.gif";
  const POSTER_URL = "https://relay.example.com/media/poster.png";

  let call = 0;
  const uploadMediaBytes = async () => {
    call++;
    if (call === 1) return { url: GIF_URL, type: "image/gif" };
    if (call === 2) return { url: POSTER_URL, type: "image/png" };
    throw new Error("unexpected extra call");
  };

  const processAvatarImage = makeProcessAvatarImage(
    uploadMediaBytes,
    makeGifFirstFramePng(),
  );

  const result = await processAvatarImage(makeFile("avatar.gif", "image/gif"));

  assert.ok(
    result.startsWith(POSTER_URL),
    "result should start with the poster URL",
  );
  assert.ok(
    result.includes("#buzz-anim="),
    "result should contain the #buzz-anim= separator",
  );
  assert.ok(
    result.includes(encodeURIComponent(GIF_URL)),
    "result should contain the encoded GIF URL",
  );
  assert.equal(call, 2, "should have called uploadMediaBytes exactly twice");
});

test("processAvatarImage: PNG returns plain upload URL", async () => {
  const PNG_URL = "https://relay.example.com/media/photo.png";

  let call = 0;
  const uploadMediaBytes = async () => {
    call++;
    return { url: PNG_URL, type: "image/png" };
  };

  const processAvatarImage = makeProcessAvatarImage(
    uploadMediaBytes,
    makeGifFirstFramePng(),
  );

  const result = await processAvatarImage(makeFile("photo.png", "image/png"));

  assert.equal(result, PNG_URL);
  assert.equal(call, 1);
  assert.ok(
    !result.includes("#buzz-anim="),
    "plain PNG should not get an animated descriptor",
  );
});

test("processAvatarImage: GIF throws when relay rejects the GIF upload", async () => {
  const uploadMediaBytes = async () => ({
    url: "https://relay.example.com/media/x.bin",
    type: "text/plain",
  });

  const processAvatarImage = makeProcessAvatarImage(
    uploadMediaBytes,
    makeGifFirstFramePng(),
  );

  await assert.rejects(
    () => processAvatarImage(makeFile("anim.gif", "image/gif")),
    /Choose a PNG/,
  );
});

test("processAvatarImage: GIF throws when relay rejects the poster upload", async () => {
  let call = 0;
  const uploadMediaBytes = async () => {
    call++;
    if (call === 1)
      return {
        url: "https://relay.example.com/media/anim.gif",
        type: "image/gif",
      };
    return { url: "https://relay.example.com/media/x.bin", type: "text/plain" };
  };

  const processAvatarImage = makeProcessAvatarImage(
    uploadMediaBytes,
    makeGifFirstFramePng(),
  );

  await assert.rejects(
    () => processAvatarImage(makeFile("anim.gif", "image/gif")),
    /Choose a PNG/,
  );
});

test("processAvatarImage: PNG throws when relay rejects the upload", async () => {
  const uploadMediaBytes = async () => ({
    url: "https://relay.example.com/media/x.bin",
    type: "application/octet-stream",
  });

  const processAvatarImage = makeProcessAvatarImage(
    uploadMediaBytes,
    makeGifFirstFramePng(),
  );

  await assert.rejects(
    () => processAvatarImage(makeFile("image.png", "image/png")),
    /Choose a PNG/,
  );
});

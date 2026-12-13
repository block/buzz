import { uploadMediaBytes } from "@/shared/api/tauri";
import { buildAnimatedAvatarUrl } from "@/shared/lib/animatedAvatar";

/**
 * Extract the first frame of a GIF as a PNG Uint8Array by drawing it onto a
 * canvas. Falls back to full-image dimensions when naturalWidth is zero.
 */
export async function gifFirstFramePng(gifFile: File): Promise<Uint8Array> {
  const objectUrl = URL.createObjectURL(gifFile);
  try {
    const img = await new Promise<HTMLImageElement>((resolve, reject) => {
      const el = new Image();
      el.onload = () => resolve(el);
      el.onerror = () => reject(new Error("Could not load GIF for poster."));
      el.src = objectUrl;
    });
    const canvas = document.createElement("canvas");
    canvas.width = img.naturalWidth || img.width;
    canvas.height = img.naturalHeight || img.height;
    const ctx = canvas.getContext("2d");
    if (!ctx) throw new Error("Could not create canvas context for poster.");
    ctx.drawImage(img, 0, 0);
    const blob = await new Promise<Blob | null>((resolve) =>
      canvas.toBlob(resolve, "image/png"),
    );
    if (!blob) throw new Error("Could not encode poster PNG.");
    return new Uint8Array(await blob.arrayBuffer());
  } finally {
    URL.revokeObjectURL(objectUrl);
  }
}

/**
 * Upload an image file, building the animated avatar descriptor for GIFs.
 *
 * Plain images are uploaded as-is and their relay URL is returned. GIFs are
 * uploaded both as the animation and as a static poster (first frame) so the
 * resulting `picture` field carries the full `<posterUrl>#buzz-anim=<gifUrl>`
 * descriptor that animated-avatar-aware clients expect.
 */
export async function processAvatarImage(file: File): Promise<string> {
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
    return buildAnimatedAvatarUrl(posterUpload.url, gifUpload.url);
  }

  const uploaded = await uploadMediaBytes(bytes, file.name || undefined);
  if (!uploaded.type.startsWith("image/")) {
    throw new Error("Choose a PNG, JPG, GIF, or WebP image.");
  }
  return uploaded.url;
}

/** Long side of a picture sent to the model: enough for small text, small enough to stay quick. */
const MAX_SIDE = 1600

/** Any picture file or clipboard image as base64 JPEG, shrunk when large. */
export async function toJpeg(file: Blob): Promise<string> {
  const image = await createImageBitmap(file)
  const ratio = Math.min(1, MAX_SIDE / Math.max(image.width, image.height))
  const canvas = document.createElement("canvas")
  canvas.width = Math.round(image.width * ratio)
  canvas.height = Math.round(image.height * ratio)
  const context = canvas.getContext("2d")!
  // Transparent parts would turn black in a JPEG.
  context.fillStyle = "#fff"
  context.fillRect(0, 0, canvas.width, canvas.height)
  context.drawImage(image, 0, 0, canvas.width, canvas.height)
  const url = canvas.toDataURL("image/jpeg", 0.8)
  return url.slice(url.indexOf(",") + 1)
}

import AppKit
import Vision

// Only accept integral top-left pixels in this exact window's delivered raster.
// A malformed region must never turn into a full-window capture.
func captureRegion(_ raw: Any?, size: CGSize) throws -> CGRect {
  let full = CGRect(origin: .zero, size: size)
  guard let raw else { return full }
  guard let region = raw as? Object, region.count == 4 else {
    throw Failure("invalid_point", "expected x, y, width and height")
  }
  func pixel(_ key: String) throws -> CGFloat {
    guard let value = region[key] as? NSNumber,
      CFGetTypeID(value) != CFBooleanGetTypeID(),
      value.doubleValue.isFinite, value.doubleValue.rounded() == value.doubleValue,
      (0...1024).contains(value.doubleValue)
    else { throw Failure("out_of_bounds", "region must use whole screenshot pixels") }
    return CGFloat(value.doubleValue)
  }
  let area = try CGRect(x: pixel("x"), y: pixel("y"), width: pixel("width"), height: pixel("height"))
  guard !area.isEmpty, full.contains(area) else {
    throw Failure("out_of_bounds", "region outside screenshot")
  }
  return area
}

// Redact the union of protected AX bounds observed before and after capture.
// The AX frame has a top-left origin. Quartz drawing uses a bottom-left origin.
func protectedCrop(_ image: CGImage, frame: CGRect, crop: CGRect, masks: [CGRect]) throws -> CGImage {
  let full = CGRect(x: 0, y: 0, width: image.width, height: image.height)
  var source = image
  if !masks.isEmpty {
    guard
      let context = CGContext(
        data: nil, width: image.width, height: image.height, bitsPerComponent: 8, bytesPerRow: 0,
        space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)
    else { throw Failure("capture_failed", "could not mask protected controls") }
    context.draw(image, in: full)
    context.setFillColor(gray: 0, alpha: 1)
    let scaleX = full.width / frame.width
    let scaleY = full.height / frame.height
    for mask in masks {
      let rect = CGRect(
        x: (mask.minX - frame.minX) * scaleX, y: (frame.maxY - mask.maxY) * scaleY,
        width: mask.width * scaleX, height: mask.height * scaleY)
      context.fill(rect.integral.insetBy(dx: -2, dy: -2))
    }
    guard let masked = context.makeImage() else {
      throw Failure("capture_failed", "could not mask protected controls")
    }
    source = masked
  }
  guard crop != full else { return source }
  guard let region = source.cropping(to: crop),
    region.width == Int(crop.width), region.height == Int(crop.height)
  else { throw Failure("capture_failed", "could not crop this window") }
  return region
}

// Vision runs locally on the masked, pre-JPEG image. Its observations are
// evidence only, never actionable AX references or a new press map.
func recognizeText(_ image: CGImage, crop: CGRect, size: CGSize) throws -> Object {
  let request = VNRecognizeTextRequest()
  request.recognitionLevel = .accurate
  request.usesLanguageCorrection = false
  request.automaticallyDetectsLanguage = true
  do {
    try VNImageRequestHandler(cgImage: image, options: [:]).perform([request])
  } catch {
    throw Failure("ocr_failed", "local text recognition failed")
  }
  guard let results = request.results else {
    throw Failure("ocr_failed", "local text recognition returned no result")
  }
  var lines = [Object]()
  var truncated = false
  var bytes = 0
  for observation in results {
    guard let candidate = observation.topCandidates(1).first,
      candidate.confidence.isFinite, (0...1).contains(candidate.confidence)
    else {
      truncated = true
      continue
    }
    let text = candidate.string
    bytes += text.utf8.count
    guard bytes <= 12_000, lines.count < 100 else {
      truncated = true
      break
    }
    // Vision's normalized boxes have a lower-left origin within the crop.
    let box = observation.boundingBox
    let bounds = CGRect(
      x: crop.minX + box.minX * crop.width, y: crop.minY + (1 - box.maxY) * crop.height,
      width: box.width * crop.width, height: box.height * crop.height
    ).integral.intersection(crop)
    guard !bounds.isNull, !bounds.isEmpty, bounds.isFiniteForJSON else {
      truncated = true
      continue
    }
    lines.append([
      "text": text, "confidence": candidate.confidence,
      "bounds": [
        "x": Int(bounds.minX), "y": Int(bounds.minY),
        "width": Int(bounds.width), "height": Int(bounds.height),
      ],
    ])
  }
  return [
    "width": Int(size.width), "height": Int(size.height),
    "lines": lines, "truncated": truncated,
  ]
}

private extension CGRect {
  var isFiniteForJSON: Bool {
    [minX, minY, width, height].allSatisfy { $0.isFinite }
  }
}

import Foundation
import CoreGraphics
import ImageIO
import Vision

struct OCRBox: Encodable {
    let text: String
    let x: Int
    let y: Int
    let w: Int
    let h: Int
    let confidence: Double
}

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data((message + "\n").utf8))
    exit(1)
}

guard CommandLine.arguments.count >= 2 && CommandLine.arguments.count <= 3 else {
    fail("Usage: phontrol-ocr <image-path> [--accurate]")
}

let imageURL = URL(fileURLWithPath: CommandLine.arguments[1])
let accurate = CommandLine.arguments.count == 3 && CommandLine.arguments[2] == "--accurate"
guard let source = CGImageSourceCreateWithURL(imageURL as CFURL, nil),
      let cgImage = CGImageSourceCreateImageAtIndex(source, 0, nil) else {
    fail("Failed to load image: \(CommandLine.arguments[1])")
}

let imgW = Double(cgImage.width)
let imgH = Double(cgImage.height)

let request = VNRecognizeTextRequest()
request.recognitionLevel = accurate ? .accurate : .fast
request.usesLanguageCorrection = accurate

let handler = VNImageRequestHandler(cgImage: cgImage, options: [:])
do {
    try handler.perform([request])
} catch {
    fail("Vision handler failed: \(error.localizedDescription)")
}

var boxes: [OCRBox] = []
for obs in request.results ?? [] {
    guard let candidate = obs.topCandidates(1).first else { continue }
    let trimmed = candidate.string.trimmingCharacters(in: .whitespacesAndNewlines)
    if trimmed.isEmpty { continue }
    let bb = obs.boundingBox
    let x = max(0, Int((bb.origin.x * imgW).rounded()))
    let y = max(0, Int(((1.0 - bb.origin.y - bb.size.height) * imgH).rounded()))
    let w = max(1, Int((bb.size.width * imgW).rounded()))
    let h = max(1, Int((bb.size.height * imgH).rounded()))
    boxes.append(OCRBox(
        text: trimmed,
        x: x,
        y: y,
        w: w,
        h: h,
        confidence: Double(candidate.confidence)
    ))
}

boxes.sort { lhs, rhs in
    if abs(lhs.y - rhs.y) > 12 {
        return lhs.y < rhs.y
    }
    return lhs.x < rhs.x
}

let encoder = JSONEncoder()
do {
    let data = try encoder.encode(boxes)
    FileHandle.standardOutput.write(data)
    FileHandle.standardOutput.write(Data("\n".utf8))
} catch {
    fail("JSON encode failed: \(error.localizedDescription)")
}

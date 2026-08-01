// Turn a full-bleed 1:1 source icon (squircle tile painted on an opaque
// background) into a 1024x1024 RGBA PNG shaped to Apple's macOS icon grid:
// the artwork clipped to a rounded rect occupying 824/1024, everything
// outside it transparent.
//
// usage: swift prepare-icon.swift <in.png> <out.png> [tileRatio] [cornerRatio]

import AppKit
import Foundation
import ImageIO
import UniformTypeIdentifiers

let args = CommandLine.arguments
guard args.count >= 3 else {
    FileHandle.standardError.write("usage: prepare-icon.swift <in.png> <out.png> [tileRatio] [cornerRatio]\n".data(using: .utf8)!)
    exit(64)
}
let inPath = args[1]
let outPath = args[2]
// Fraction of the source width occupied by the painted tile.
let tileRatio = args.count > 3 ? (Double(args[3]) ?? 0.82) : 0.82
// Corner radius as a fraction of the tile width (macOS squircle ≈ 22.4%).
let cornerRatio = args.count > 4 ? (Double(args[4]) ?? 0.2237) : 0.2237

guard let src = NSImage(contentsOfFile: inPath),
      let srcCG = src.cgImage(forProposedRect: nil, context: nil, hints: nil)
else {
    FileHandle.standardError.write("cannot read \(inPath)\n".data(using: .utf8)!)
    exit(65)
}

let w = Double(srcCG.width)
let tile = (w * tileRatio).rounded()
let origin = ((w - tile) / 2.0).rounded()
guard let cropped = srcCG.cropping(to: CGRect(x: origin, y: origin, width: tile, height: tile)) else {
    FileHandle.standardError.write("crop failed\n".data(using: .utf8)!)
    exit(66)
}

let canvas = 1024.0
let content = 824.0
let inset = (canvas - content) / 2.0

guard let ctx = CGContext(
    data: nil,
    width: Int(canvas),
    height: Int(canvas),
    bitsPerComponent: 8,
    bytesPerRow: 0,
    space: CGColorSpaceCreateDeviceRGB(),
    bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
) else {
    FileHandle.standardError.write("context failed\n".data(using: .utf8)!)
    exit(67)
}

ctx.interpolationQuality = .high
ctx.clear(CGRect(x: 0, y: 0, width: canvas, height: canvas))
let rect = CGRect(x: inset, y: inset, width: content, height: content)
let radius = content * cornerRatio
ctx.addPath(CGPath(roundedRect: rect, cornerWidth: radius, cornerHeight: radius, transform: nil))
ctx.clip()
ctx.draw(cropped, in: rect)

guard let out = ctx.makeImage(),
      let dest = CGImageDestinationCreateWithURL(
          URL(fileURLWithPath: outPath) as CFURL, UTType.png.identifier as CFString, 1, nil)
else {
    FileHandle.standardError.write("encode failed\n".data(using: .utf8)!)
    exit(68)
}
CGImageDestinationAddImage(dest, out, nil)
guard CGImageDestinationFinalize(dest) else { exit(69) }
print("wrote \(outPath)")

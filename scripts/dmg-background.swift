// Draws the disk image window background. Usage:
//   swift scripts/dmg-background.swift "$TMPDIR"
//   tiffutil -cathidpicheck "$TMPDIR/background.png" "$TMPDIR/background@2x.png" -out src-tauri/dmg/background.tiff

import AppKit

// 660 x 400 window; Finder icon centres at (180, 170) and (480, 170), measured from the top left.
let width: CGFloat = 660
let height: CGFloat = 400
let iconY: CGFloat = 170

func draw(scale: CGFloat, to path: String) {
    let rep = NSBitmapImageRep(
        bitmapDataPlanes: nil, pixelsWide: Int(width * scale), pixelsHigh: Int(height * scale),
        bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
        colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
    rep.size = NSSize(width: width, height: height)
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)

    NSColor(srgbRed: 0.965, green: 0.965, blue: 0.972, alpha: 1).setFill()
    NSRect(x: 0, y: 0, width: width, height: height).fill()

    // Arrow from the app towards Applications (AppKit's origin is bottom left).
    let y = height - iconY
    let gray = NSColor(srgbRed: 0.56, green: 0.56, blue: 0.58, alpha: 1)
    gray.setStroke()
    let shaft = NSBezierPath()
    shaft.lineWidth = 6
    shaft.lineCapStyle = .round
    shaft.move(to: NSPoint(x: 268, y: y))
    shaft.line(to: NSPoint(x: 386, y: y))
    shaft.stroke()
    let head = NSBezierPath()
    head.lineWidth = 6
    head.lineCapStyle = .round
    head.lineJoinStyle = .round
    head.move(to: NSPoint(x: 370, y: y + 18))
    head.line(to: NSPoint(x: 390, y: y))
    head.line(to: NSPoint(x: 370, y: y - 18))
    head.stroke()

    let text = "Drag Edge Cowork to Applications to install it" as NSString
    let attrs: [NSAttributedString.Key: Any] = [
        .font: NSFont.systemFont(ofSize: 15, weight: .regular),
        .foregroundColor: NSColor(srgbRed: 0.43, green: 0.43, blue: 0.45, alpha: 1),
    ]
    let size = text.size(withAttributes: attrs)
    text.draw(at: NSPoint(x: (width - size.width) / 2, y: 70), withAttributes: attrs)

    NSGraphicsContext.restoreGraphicsState()
    try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: path))
}

let dir = CommandLine.arguments[1]
draw(scale: 1, to: dir + "/background.png")
draw(scale: 2, to: dir + "/background@2x.png")

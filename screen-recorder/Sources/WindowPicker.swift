import CoreGraphics
import Foundation
import ImageIO

func listWindows() async {
    // CGWindowListCopyWindowInfo does not require Screen Recording permission —
    // it only returns metadata (title, app, ID), not pixel content.
    let options: CGWindowListOption = [.optionOnScreenOnly, .excludeDesktopElements]
    guard let list = CGWindowListCopyWindowInfo(options, kCGNullWindowID) as? [[String: Any]] else {
        emitError(id: "", message: "list_windows: CGWindowListCopyWindowInfo failed")
        return
    }

    var seen = Set<UInt32>()
    var windows: [WindowInfo] = []

    for info in list {
        guard
            let windowID   = info[kCGWindowNumber as String] as? UInt32,
            let ownerName  = info[kCGWindowOwnerName as String] as? String,
            let windowName = info[kCGWindowName as String] as? String,
            !windowName.isEmpty,
            !seen.contains(windowID)
        else { continue }
        // skip tiny helper windows (toolbars, popovers) that can't be a meeting
        if let b = info[kCGWindowBounds as String] as? [String: Any],
           let w = b["Width"] as? Double, let h = b["Height"] as? Double,
           w < 160 || h < 100 { continue }
        seen.insert(windowID)
        windows.append(WindowInfo(id: windowID, title: windowName, app: ownerName))
    }

    emitWindows(windows)

    // Thumbnails arrive afterwards, one by one, so the picker opens instantly and
    // cards fill in as they're captured. Needs Screen Recording permission for real pixels.
    let ids = windows.map { $0.id }
    Task.detached(priority: .userInitiated) {
        for id in ids {
            if let path = captureWindowThumbnail(windowId: id, maxWidth: 480) {
                emitWindowThumbnail(id: id, path: path)
            }
        }
    }
}

func captureWindowThumbnail(windowId: UInt32, maxWidth: Int) -> String? {
    guard let image = CGWindowListCreateImage(
        .null, .optionIncludingWindow, windowId, [.boundsIgnoreFraming, .nominalResolution]
    ), image.width > 0, image.height > 0 else { return nil }

    let scale = min(1.0, Double(maxWidth) / Double(image.width))
    let w = max(1, Int(Double(image.width) * scale))
    let h = max(1, Int(Double(image.height) * scale))
    guard let ctx = CGContext(
        data: nil, width: w, height: h, bitsPerComponent: 8, bytesPerRow: 0,
        space: CGColorSpaceCreateDeviceRGB(),
        bitmapInfo: CGImageAlphaInfo.noneSkipFirst.rawValue
    ) else { return nil }
    ctx.interpolationQuality = .medium
    ctx.draw(image, in: CGRect(x: 0, y: 0, width: w, height: h))
    guard let small = ctx.makeImage() else { return nil }

    let path = NSTemporaryDirectory() + "mtt-thumb-\(windowId).jpg"
    guard let dest = CGImageDestinationCreateWithURL(URL(fileURLWithPath: path) as CFURL, "public.jpeg" as CFString, 1, nil) else { return nil }
    CGImageDestinationAddImage(dest, small, [kCGImageDestinationLossyCompressionQuality as String: 0.7] as CFDictionary)
    guard CGImageDestinationFinalize(dest) else { return nil }
    return path
}

func captureWindowScreenshot(windowId: UInt32) -> String? {
    guard let image = CGWindowListCreateImage(
        .null,
        .optionIncludingWindow,
        windowId,
        [.boundsIgnoreFraming, .bestResolution]
    ) else { return nil }

    let tempPath = NSTemporaryDirectory() + "mtt-preview-\(windowId).png"
    let url = URL(fileURLWithPath: tempPath)

    guard let dest = CGImageDestinationCreateWithURL(url as CFURL, "public.png" as CFString, 1, nil) else { return nil }
    CGImageDestinationAddImage(dest, image, nil)
    guard CGImageDestinationFinalize(dest) else { return nil }
    return tempPath
}

import AVFoundation
import Foundation
import Photos

final class SendableBox<T>: @unchecked Sendable {
    var value: T
    init(_ value: T) { self.value = value }
}

func stderrPrint(_ msg: String) {
    if let data = (msg + "\n").data(using: .utf8) {
        FileHandle.standardError.write(data)
    }
}

func requestPhotosAuth() -> Bool {
    let current = PHPhotoLibrary.authorizationStatus(for: .readWrite)
    if current == .authorized || current == .limited {
        return true
    }
    if current == .denied || current == .restricted {
        return false
    }

    let sem = DispatchSemaphore(value: 0)
    let resultBox = SendableBox<PHAuthorizationStatus>(.notDetermined)
    PHPhotoLibrary.requestAuthorization(for: .readWrite) { status in
        resultBox.value = status
        sem.signal()
    }
    sem.wait()
    return resultBox.value == .authorized || resultBox.value == .limited
}

func candidateResources(for asset: PHAsset, kind: String) -> [PHAssetResource] {
    let resources = PHAssetResource.assetResources(for: asset)
    switch kind {
    case "live_photo_video":
        return resources.filter { $0.type == .pairedVideo || $0.type == .fullSizePairedVideo }
    case "video":
        let primary = resources.filter { $0.type == .video }
        let full = resources.filter { $0.type == .fullSizeVideo }
        return primary + full
    default:
        let primary = resources.filter { $0.type == .photo }
        let full = resources.filter { $0.type == .fullSizePhoto }
        let rest = resources.filter { $0.type != .photo && $0.type != .fullSizePhoto }
        return primary + full + rest
    }
}

func tryWriteResource(_ resource: PHAssetResource, to destURL: URL) -> Error? {
    let reqOpts = PHAssetResourceRequestOptions()
    reqOpts.isNetworkAccessAllowed = true

    if FileManager.default.fileExists(atPath: destURL.path) {
        try? FileManager.default.removeItem(at: destURL)
    }

    let sem = DispatchSemaphore(value: 0)
    let errBox = SendableBox<Error?>(nil)
    PHAssetResourceManager.default().writeData(for: resource, toFile: destURL, options: reqOpts) { err in
        errBox.value = err
        sem.signal()
    }
    sem.wait()
    return errBox.value
}

func tryRequestResourceData(_ resource: PHAssetResource, to destURL: URL) -> Error? {
    let reqOpts = PHAssetResourceRequestOptions()
    reqOpts.isNetworkAccessAllowed = true

    if FileManager.default.fileExists(atPath: destURL.path) {
        try? FileManager.default.removeItem(at: destURL)
    }
    FileManager.default.createFile(atPath: destURL.path, contents: nil)
    guard let fh = try? FileHandle(forWritingTo: destURL) else {
        return NSError(domain: "icloud-bd-photokit", code: 4, userInfo: [NSLocalizedDescriptionKey: "Cannot open destination file"])
    }

    let sem = DispatchSemaphore(value: 0)
    let errBox = SendableBox<Error?>(nil)
    let fhBox = SendableBox<FileHandle>(fh)

    PHAssetResourceManager.default().requestData(
        for: resource,
        options: reqOpts,
        dataReceivedHandler: { chunk in
            fhBox.value.write(chunk)
        },
        completionHandler: { err in
            try? fhBox.value.close()
            errBox.value = err
            sem.signal()
        }
    )
    sem.wait()
    if errBox.value != nil {
        try? FileManager.default.removeItem(at: destURL)
    }
    return errBox.value
}

func tryFallbackImageManagerVideo(_ asset: PHAsset, to destURL: URL) -> Error? {
    let opts = PHVideoRequestOptions()
    opts.isNetworkAccessAllowed = true
    opts.deliveryMode = .highQualityFormat
    opts.version = .original

    let sem = DispatchSemaphore(value: 0)
    let errBox = SendableBox<Error?>(nil)
    let urlBox = SendableBox<URL?>(nil)

    PHImageManager.default().requestAVAsset(forVideo: asset, options: opts) { avAsset, _, info in
        if let urlAsset = avAsset as? AVURLAsset {
            urlBox.value = urlAsset.url
        } else if let err = info?[PHImageErrorKey] as? Error {
            errBox.value = err
        } else {
            errBox.value = NSError(
                domain: "icloud-bd-photokit",
                code: 3169,
                userInfo: [NSLocalizedDescriptionKey: "PHImageManager did not return an AVURLAsset"]
            )
        }
        sem.signal()
    }
    sem.wait()

    if let srcURL = urlBox.value {
        do {
            if FileManager.default.fileExists(atPath: destURL.path) {
                try FileManager.default.removeItem(at: destURL)
            }
            try FileManager.default.copyItem(at: srcURL, to: destURL)
            return nil
        } catch {
            return error
        }
    }
    return errBox.value
}

func tryFallbackImageManagerPhoto(_ asset: PHAsset, to destURL: URL) -> Error? {
    let opts = PHImageRequestOptions()
    opts.isNetworkAccessAllowed = true
    opts.version = .original
    opts.deliveryMode = .highQualityFormat
    opts.isSynchronous = false

    let sem = DispatchSemaphore(value: 0)
    let errBox = SendableBox<Error?>(nil)
    let dataBox = SendableBox<Data?>(nil)

    PHImageManager.default().requestImageDataAndOrientation(for: asset, options: opts) { data, _, _, info in
        if let data = data {
            dataBox.value = data
        } else if let err = info?[PHImageErrorKey] as? Error {
            errBox.value = err
        } else {
            errBox.value = NSError(
                domain: "icloud-bd-photokit",
                code: 3169,
                userInfo: [NSLocalizedDescriptionKey: "PHImageManager returned no image data"]
            )
        }
        sem.signal()
    }
    sem.wait()

    if let data = dataBox.value {
        do {
            try data.write(to: destURL, options: .atomic)
            return nil
        } catch {
            return error
        }
    }
    return errBox.value
}

func exportSingle(uuid: String, kind: String, destPath: String) -> Int32 {
    let opts = PHFetchOptions()
    opts.includeAllBurstAssets = true
    opts.includeHiddenAssets = false

    let candidates = ["\(uuid)/L0/001", uuid]
    let fetch = PHAsset.fetchAssets(withLocalIdentifiers: candidates, options: opts)
    guard let asset = fetch.firstObject else {
        stderrPrint("PhotoKit: asset not found for UUID \(uuid)")
        return 2
    }

    let resources = candidateResources(for: asset, kind: kind)
    if resources.isEmpty && kind != "video" && kind != "photo" {
        stderrPrint("PhotoKit: no matching \(kind) resource for UUID \(uuid)")
        return 3
    }

    let destURL = URL(fileURLWithPath: destPath)
    let parentDir = destURL.deletingLastPathComponent()
    do {
        try FileManager.default.createDirectory(at: parentDir, withIntermediateDirectories: true)
    } catch {
        stderrPrint("PhotoKit: failed preparing destination \(destPath): \(error.localizedDescription)")
        return 4
    }

    var lastErr: Error?
    for resource in resources {
        if let err = tryWriteResource(resource, to: destURL) {
            lastErr = err
            if let err2 = tryRequestResourceData(resource, to: destURL) {
                lastErr = err2
            } else {
                return 0
            }
        } else {
            return 0
        }
    }

    if kind == "video" {
        if let err = tryFallbackImageManagerVideo(asset, to: destURL) {
            lastErr = err
        } else {
            return 0
        }
    } else if kind == "photo" {
        if let err = tryFallbackImageManagerPhoto(asset, to: destURL) {
            lastErr = err
        } else {
            return 0
        }
    }

    let msg = lastErr?.localizedDescription ?? "unknown error"
    stderrPrint("PhotoKit: failed exporting \(uuid) (\(kind)): \(msg)")
    return 5
}

let args = CommandLine.arguments
var checkAuthOnly = false
var uuidArg: String?
var kindArg = "photo"
var destArg: String?

var i = 1
while i < args.count {
    switch args[i] {
    case "--check-auth":
        checkAuthOnly = true
        i += 1
    case "--uuid":
        if i + 1 < args.count { uuidArg = args[i + 1]; i += 2 } else { i += 1 }
    case "--kind":
        if i + 1 < args.count { kindArg = args[i + 1]; i += 2 } else { i += 1 }
    case "--dest":
        if i + 1 < args.count { destArg = args[i + 1]; i += 2 } else { i += 1 }
    default:
        i += 1
    }
}

guard requestPhotosAuth() else {
    stderrPrint("PhotoKit: Photos library permission denied. Grant access in System Settings -> Privacy & Security -> Photos.")
    exit(10)
}

if checkAuthOnly {
    print("OK")
    exit(0)
}

guard let uuid = uuidArg, let dest = destArg else {
    stderrPrint("Usage: icloud-bd-photokit --check-auth | --uuid <UUID> --kind <photo|video|live_photo_video> --dest <path>")
    exit(1)
}

exit(exportSingle(uuid: uuid, kind: kindArg, destPath: dest))

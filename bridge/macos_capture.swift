import Foundation
import AVFoundation
import VideoToolbox
import CoreVideo
import CoreMedia
import CoreImage

private final class CaptureController: NSObject, AVCaptureVideoDataOutputSampleBufferDelegate {
    static let shared = CaptureController()

    private let queue = DispatchQueue(label: "vds.capture.queue", qos: .userInteractive)
    private let rawTapQueue = DispatchQueue(label: "vds.rawtap.queue", qos: .utility)
    private let ciContext = CIContext(options: [.useSoftwareRenderer: false])
    private let rawTapStateLock = NSLock()
    private var rawTapBusy = false
    private var rawTapBuffer = [UInt8](repeating: 0, count: 640 * 360 * 4)

    private var session: AVCaptureSession?
    private var vtSession: VTCompressionSession?

    private var seq: UInt64 = 0
    private var rawCapCount: UInt64 = 0
    private var gopFrames: UInt32 = 15
    private var rawTapStride: UInt32 = 3
    private var targetWidth: UInt32 = 1280
    private var targetHeight: UInt32 = 720
    private var targetFps: UInt32 = 30
    private var lastSubmittedPtsUs: Int64 = -1
    private var forceNextIdr = true

    private var ctx: UnsafeMutableRawPointer?
    private var onEncoded: VdsEncodedCallback?
    private var onRawTap: VdsRawTapCallback?

    static func discoverDevices() -> [(device: AVCaptureDevice, type: String)] {
        var out: [(AVCaptureDevice, String)] = []
        let builtIn = AVCaptureDevice.DiscoverySession(
            deviceTypes: [.builtInWideAngleCamera], mediaType: .video, position: .unspecified
        ).devices
        for d in builtIn { out.append((d, "builtin")) }

        if #available(macOS 14.0, *) {
            let ext = AVCaptureDevice.DiscoverySession(
                deviceTypes: [.external], mediaType: .video, position: .unspecified
            ).devices
            for d in ext { out.append((d, "external")) }

            let cont = AVCaptureDevice.DiscoverySession(
                deviceTypes: [.continuityCamera], mediaType: .video, position: .unspecified
            ).devices
            for d in cont { out.append((d, "continuity")) }
        } else {
            let ext = AVCaptureDevice.DiscoverySession(
                deviceTypes: [.externalUnknown], mediaType: .video, position: .unspecified
            ).devices
            for d in ext {
                let isCont = d.localizedName.lowercased().contains("iphone")
                    || d.localizedName.lowercased().contains("continuity")
                out.append((d, isCont ? "continuity" : "external"))
            }
        }
        return out.sorted { $0.0.uniqueID < $1.0.uniqueID }
    }

    func start(
        uniqueID: String, width: UInt32, height: UInt32, fps: UInt32,
        bitrate: UInt32, gop: UInt32, rawStride: UInt32,
        ctx: UnsafeMutableRawPointer?, encCb: VdsEncodedCallback?, rawCb: VdsRawTapCallback?
    ) -> String? {
        stop()
        let devices = Self.discoverDevices()
        guard let device = devices.first(where: { $0.device.uniqueID == uniqueID })?.device else {
            return nil
        }

        self.targetWidth = width
        self.targetHeight = height
        self.targetFps = max(1, fps)
        self.gopFrames = max(5, gop)
        self.rawTapStride = rawStride
        self.ctx = ctx
        self.onEncoded = encCb
        self.onRawTap = rawCb
        self.seq = 0
        self.rawCapCount = 0
        self.lastSubmittedPtsUs = -1
        self.forceNextIdr = true

        guard configureVideoToolbox(width: width, height: height, fps: self.targetFps, bitrate: bitrate, gop: self.gopFrames) else {
            stop()
            return nil
        }

        let capSession = AVCaptureSession()
        capSession.beginConfiguration()
        guard let input = try? AVCaptureDeviceInput(device: device), capSession.canAddInput(input) else {
            capSession.commitConfiguration()
            stop()
            return nil
        }
        capSession.addInput(input)

        configureDeviceFormatAndFps(device: device, width: width, height: height, fps: self.targetFps)

        let output = AVCaptureVideoDataOutput()
        output.videoSettings = [
            kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        ]
        output.alwaysDiscardsLateVideoFrames = true
        output.setSampleBufferDelegate(self, queue: queue)
        guard capSession.canAddOutput(output) else {
            capSession.commitConfiguration()
            stop()
            return nil
        }
        capSession.addOutput(output)
        capSession.commitConfiguration()

        self.session = capSession
        capSession.startRunning()
        return device.localizedName
    }

    private func configureDeviceFormatAndFps(device: AVCaptureDevice, width: UInt32, height: UInt32, fps: UInt32) {
        let reqFps = Double(fps)
        var bestFormat: AVCaptureDevice.Format?
        var bestScore = Int.max

        for fmt in device.formats {
            let desc = CMVideoFormatDescriptionGetDimensions(fmt.formatDescription)
            let supportsFps = fmt.videoSupportedFrameRateRanges.contains {
                reqFps >= $0.minFrameRate - 0.1 && reqFps <= $0.maxFrameRate + 0.1
            }
            let dimDiff = abs(Int(desc.width) - Int(width)) + abs(Int(desc.height) - Int(height))
            let penalty = (Int(desc.width) < Int(width) || Int(desc.height) < Int(height)) ? 10_000 : 0
            let fpsPenalty = supportsFps ? 0 : 5_000
            let score = dimDiff + penalty + fpsPenalty
            if score < bestScore {
                bestScore = score
                bestFormat = fmt
            }
        }

        guard (try? device.lockForConfiguration()) != nil else { return }
        defer { device.unlockForConfiguration() }

        if let fmt = bestFormat {
            device.activeFormat = fmt
        }
        let ranges = device.activeFormat.videoSupportedFrameRateRanges
        if let bestRange = ranges.min(by: {
            let d0 = max(0.0, $0.minFrameRate - reqFps) + max(0.0, reqFps - $0.maxFrameRate)
            let d1 = max(0.0, $1.minFrameRate - reqFps) + max(0.0, reqFps - $1.maxFrameRate)
            return d0 < d1
        }) {
            let clampedFps = min(max(reqFps, bestRange.minFrameRate), bestRange.maxFrameRate)
            let dur = CMTime(value: 1, timescale: CMTimeScale(max(1, Int32(clampedFps.rounded()))))
            let minDur = CMTimeMaximum(bestRange.minFrameDuration, CMTimeMinimum(dur, bestRange.maxFrameDuration))
            device.activeVideoMinFrameDuration = minDur
            device.activeVideoMaxFrameDuration = minDur
        }
    }

    func stop() {
        session?.stopRunning()
        session = nil
        queue.sync {}
        rawTapQueue.sync {}
        if let vt = vtSession {
            VTCompressionSessionCompleteFrames(vt, untilPresentationTimeStamp: .invalid)
            VTCompressionSessionInvalidate(vt)
            vtSession = nil
        }
        ctx = nil
        onEncoded = nil
        onRawTap = nil
    }

    func requestIDR() { queue.async { self.forceNextIdr = true } }

    private func configureVideoToolbox(width: UInt32, height: UInt32, fps: UInt32, bitrate: UInt32, gop: UInt32) -> Bool {
        var vt: VTCompressionSession?
        let encoderSpec: [String: Any] = [
            kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder as String: true
        ]
        let status = VTCompressionSessionCreate(
            allocator: nil,
            width: Int32(width),
            height: Int32(height),
            codecType: kCMVideoCodecType_H264,
            encoderSpecification: encoderSpec as CFDictionary,
            imageBufferAttributes: nil,
            compressedDataAllocator: nil,
            outputCallback: vtOutputCallback,
            refcon: Unmanaged.passUnretained(self).toOpaque(),
            compressionSessionOut: &vt
        )
        guard status == noErr, let vt else { return false }
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_ProfileLevel, value: kVTProfileLevel_H264_Baseline_AutoLevel)
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_AllowFrameReordering, value: kCFBooleanFalse)
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_MaxKeyFrameInterval, value: NSNumber(value: gop))
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_ExpectedFrameRate, value: NSNumber(value: fps))
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_AverageBitRate, value: NSNumber(value: bitrate))
        let bytesPerSecCap = Int(Double(bitrate) / 8.0 * 1.5)
        let limits: [NSNumber] = [NSNumber(value: bytesPerSecCap), NSNumber(value: 1)]
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_DataRateLimits, value: limits as CFArray)
        VTCompressionSessionPrepareToEncodeFrames(vt)
        self.vtSession = vt
        return true
    }

    func captureOutput(_ output: AVCaptureOutput, didOutput sampleBuffer: CMSampleBuffer, from connection: AVCaptureConnection) {
        guard let vt = vtSession, let pb = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }
        let pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
        let ptsUs = CMTimeConvertScale(pts, timescale: 1_000_000, method: .default).value

        rawCapCount += 1
        let minStepUs = Int64(1_000_000 / UInt64(max(1, targetFps)))
        if lastSubmittedPtsUs >= 0 && (ptsUs - lastSubmittedPtsUs) < (minStepUs * 85 / 100) {
            return
        }
        lastSubmittedPtsUs = ptsUs
        seq += 1

        let (luma, hash) = sampleLumaAndHash(pb)

        var frameProps: [String: Any] = [:]
        if forceNextIdr || (seq % UInt64(gopFrames) == 1) {
            frameProps[kVTEncodeFrameOptionKey_ForceKeyFrame as String] = true
            forceNextIdr = false
        }

        let meta = UnsafeMutablePointer<(UInt64, Int64, Float, UInt64)>.allocate(capacity: 1)
        meta.initialize(to: (seq, ptsUs, luma, hash))

        let encStatus = VTCompressionSessionEncodeFrame(
            vt, imageBuffer: pb, presentationTimeStamp: pts,
            duration: CMTime(value: 1, timescale: Int32(max(1, targetFps))),
            frameProperties: frameProps.isEmpty ? nil : frameProps as CFDictionary,
            sourceFrameRefcon: meta, infoFlagsOut: nil
        )
        if encStatus != noErr {
            meta.deinitialize(count: 1)
            meta.deallocate()
            return
        }

        if rawTapStride > 0, let rawCb = onRawTap, (seq % UInt64(rawTapStride) == 0) {
            scheduleDownscaledRawTap(pb: pb, seq: seq, ptsUs: ptsUs, luma: luma, cb: rawCb)
        }
    }

    private func sampleLumaAndHash(_ pb: CVPixelBuffer) -> (Float, UInt64) {
        CVPixelBufferLockBaseAddress(pb, .readOnly)
        defer { CVPixelBufferUnlockBaseAddress(pb, .readOnly) }
        guard let yPtr = CVPixelBufferGetBaseAddressOfPlane(pb, 0) else { return (128.0, 0) }
        let stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0)
        let h = CVPixelBufferGetHeightOfPlane(pb, 0)
        let w = CVPixelBufferGetWidthOfPlane(pb, 0)
        guard w > 0, h > 0 else { return (128.0, 0) }
        let buf = yPtr.assumingMemoryBound(to: UInt8.self)
        var sum: UInt64 = 0
        var hash: UInt64 = 14695981039346656037
        let samples = 64
        let midRow = (h / 2) * stride
        for i in 0..<samples {
            let yVal = buf[(i * h / samples) * stride + (i * w / samples)]
            sum += UInt64(yVal)
            hash = (hash ^ UInt64(buf[midRow + (i * w / samples)])) &* 1099511628211
        }
        return (Float(sum) / Float(samples), hash)
    }

    private func scheduleDownscaledRawTap(pb: CVPixelBuffer, seq: UInt64, ptsUs: Int64, luma: Float, cb: VdsRawTapCallback) {
        rawTapStateLock.lock()
        if rawTapBusy {
            rawTapStateLock.unlock()
            return
        }
        rawTapBusy = true
        rawTapStateLock.unlock()

        rawTapQueue.async { [weak self] in
            guard let self else { return }
            defer {
                self.rawTapStateLock.lock()
                self.rawTapBusy = false
                self.rawTapStateLock.unlock()
            }
            guard let currentCtx = self.ctx else { return }
            let tw = 640, th = 360
            let img = CIImage(cvPixelBuffer: pb)
            let sx = CGFloat(tw) / max(1.0, img.extent.width)
            let sy = CGFloat(th) / max(1.0, img.extent.height)
            let scaled = img.transformed(by: CGAffineTransform(scaleX: sx, y: sy))
            self.ciContext.render(
                scaled, toBitmap: &self.rawTapBuffer, rowBytes: tw * 4,
                bounds: CGRect(x: 0, y: 0, width: tw, height: th),
                format: .RGBA8, colorSpace: CGColorSpaceCreateDeviceRGB()
            )
            self.rawTapBuffer.withUnsafeBufferPointer { ptr in
                cb(currentCtx, seq, ptsUs, UInt32(tw), UInt32(th), ptr.baseAddress, UInt32(self.rawTapBuffer.count), luma)
            }
        }
    }

    fileprivate func handleEncoded(status: OSStatus, refcon: UnsafeMutableRawPointer?, sampleBuffer: CMSampleBuffer?) {
        guard let refcon else { return }
        let meta = refcon.assumingMemoryBound(to: (UInt64, Int64, Float, UInt64).self)
        let (fSeq, fPtsUs, fLuma, fHash) = meta.move()
        meta.deallocate()

        guard status == noErr, let sb = sampleBuffer,
              let block = CMSampleBufferGetDataBuffer(sb),
              let encCb = onEncoded else { return }

        var isKeyframe = true
        if let arr = CMSampleBufferGetSampleAttachmentsArray(sb, createIfNecessary: false) as? [[CFString: Any]],
           let first = arr.first,
           let notSync = first[kCMSampleAttachmentKey_NotSync] as? Bool {
            isKeyframe = !notSync
        }

        var naluLenSize: Int32 = 4
        var spsData = Data(), ppsData = Data()
        if let fmt = CMSampleBufferGetFormatDescription(sb) {
            var spsPtr: UnsafePointer<UInt8>?, spsLen = 0
            var ppsPtr: UnsafePointer<UInt8>?, ppsLen = 0
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                fmt, parameterSetIndex: 0, parameterSetPointerOut: &spsPtr,
                parameterSetSizeOut: &spsLen, parameterSetCountOut: nil, nalUnitHeaderLengthOut: &naluLenSize
            )
            if isKeyframe {
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    fmt, parameterSetIndex: 1, parameterSetPointerOut: &ppsPtr,
                    parameterSetSizeOut: &ppsLen, parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil
                )
                if let s = spsPtr, spsLen > 0 { spsData = Data(bytes: s, count: spsLen) }
                if let p = ppsPtr, ppsLen > 0 { ppsData = Data(bytes: p, count: ppsLen) }
            }
        }

        let totalLen = CMBlockBufferGetDataLength(block)
        guard totalLen > 0 else { return }
        var avcc = Data(count: totalLen)
        let copyErr = avcc.withUnsafeMutableBytes { dst in
            CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: totalLen, destination: dst.baseAddress!)
        }
        guard copyErr == kCMBlockBufferNoErr else { return }

        avcc.withUnsafeBytes { avccBuf in
            spsData.withUnsafeBytes { spsBuf in
                ppsData.withUnsafeBytes { ppsBuf in
                    encCb(
                        self.ctx, fSeq, fPtsUs, isKeyframe, targetWidth, targetHeight, UInt8(clamping: naluLenSize),
                        avccBuf.baseAddress?.assumingMemoryBound(to: UInt8.self), UInt32(avcc.count),
                        spsBuf.baseAddress?.assumingMemoryBound(to: UInt8.self), UInt32(spsData.count),
                        ppsBuf.baseAddress?.assumingMemoryBound(to: UInt8.self), UInt32(ppsData.count),
                        fLuma, fHash
                    )
                }
            }
        }
    }
}

private let vtOutputCallback: VTCompressionOutputCallback = { outputCtx, sourceFrameRefcon, status, _, sampleBuffer in
    guard let outputCtx else { return }
    Unmanaged<CaptureController>.fromOpaque(outputCtx).takeUnretainedValue()
        .handleEncoded(status: status, refcon: sourceFrameRefcon, sampleBuffer: sampleBuffer)
}

@_cdecl("vds_tcc_status")
public func vds_tcc_status() -> Int32 {
    Int32(AVCaptureDevice.authorizationStatus(for: .video).rawValue)
}

@_cdecl("vds_list_cameras_json")
public func vds_list_cameras_json() -> UnsafeMutablePointer<CChar>? {
    let list = CaptureController.discoverDevices().enumerated().map { idx, entry -> [String: Any] in
        [
            "index": idx,
            "unique_id": entry.device.uniqueID,
            "name": entry.device.localizedName,
            "device_type": entry.type,
            "is_continuity": entry.type == "continuity",
        ]
    }
    guard let json = try? JSONSerialization.data(withJSONObject: list),
          let str = String(data: json, encoding: .utf8) else { return nil }
    return strdup(str)
}

@_cdecl("vds_free_string")
public func vds_free_string(ptr: UnsafeMutablePointer<CChar>?) { free(ptr) }

@_cdecl("vds_capture_start")
public func vds_capture_start(
    device_unique_id: UnsafePointer<CChar>?, width: UInt32, height: UInt32, fps: UInt32,
    bitrate_bps: UInt32, gop_frames: UInt32, raw_tap_stride: UInt32,
    ctx: UnsafeMutableRawPointer?, on_encoded: VdsEncodedCallback?, on_raw_tap: VdsRawTapCallback?,
    out_name_buf: UnsafeMutablePointer<CChar>?, out_name_cap: Int32
) -> Bool {
    guard let device_unique_id, let uid = String(validatingUTF8: device_unique_id) else { return false }
    guard let name = CaptureController.shared.start(
        uniqueID: uid, width: width, height: height, fps: fps,
        bitrate: bitrate_bps, gop: gop_frames, rawStride: raw_tap_stride,
        ctx: ctx, encCb: on_encoded, rawCb: on_raw_tap
    ) else { return false }
    if let buf = out_name_buf, out_name_cap > 0 {
        _ = name.withCString { strncpy(buf, $0, Int(out_name_cap) - 1) }
        buf[Int(out_name_cap) - 1] = 0
    }
    return true
}

@_cdecl("vds_capture_stop")
public func vds_capture_stop() { CaptureController.shared.stop() }

@_cdecl("vds_capture_force_idr")
public func vds_capture_force_idr() { CaptureController.shared.requestIDR() }

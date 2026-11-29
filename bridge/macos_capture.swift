import Foundation
import AVFoundation
import VideoToolbox
import CoreVideo
import CoreMedia
import CoreImage
import Vision

private struct EncodedFrameMeta {
    var seq: UInt64 = 0
    var ptsUs: Int64 = 0
    var luma: Float = 128.0
    var hash: UInt64 = 0
}

private final class CaptureController: NSObject, AVCaptureVideoDataOutputSampleBufferDelegate {
    static let shared = CaptureController()

    private static let deviceColorSpace = CGColorSpaceCreateDeviceRGB()
    private static let forceKeyFrameProps: CFDictionary = [
        kVTEncodeFrameOptionKey_ForceKeyFrame as String: true
    ] as CFDictionary

    private let queue = DispatchQueue(label: "vds.capture.queue", qos: .userInteractive)
    private let rawTapQueue = DispatchQueue(label: "vds.rawtap.queue", qos: .utility)
    private let visionQueue = DispatchQueue(label: "vds.vision.queue", qos: .userInitiated)
    private lazy var ciContext = CIContext(options: [.useSoftwareRenderer: false])
    private let rawTapStateLock = NSLock()
    private var rawTapEnabled = false
    private var rawTapBusy = false
    private var rawTapBuffer: [UInt8] = []
    private var scratchAvcc: [UInt8] = []
    private let metaRing: UnsafeMutablePointer<EncodedFrameMeta>

    private let visionStateLock = NSLock()
    private var visionEnabled = false
    private var visionBusy = false
    private lazy var visionPoseReq = VNDetectHumanBodyPoseRequest()
    private lazy var visionRectReq: VNDetectHumanRectanglesRequest = {
        let req = VNDetectHumanRectanglesRequest()
        req.upperBodyOnly = false
        return req
    }()

    private var session: AVCaptureSession?
    private var vtSession: VTCompressionSession?

    private var seq: UInt64 = 0
    private var rawCapCount: UInt64 = 0
    private var gopFrames: UInt32 = 15
    private var rawTapStride: UInt32 = 3
    private var targetWidth: UInt32 = 1280
    private var targetHeight: UInt32 = 720
    private var targetFps: UInt32 = 30
    private var nextAllowedPtsUs: Int64 = -1
    private var forceNextIdr = true

    private override init() {
        self.metaRing = UnsafeMutablePointer<EncodedFrameMeta>.allocate(capacity: 64)
        self.metaRing.initialize(repeating: EncodedFrameMeta(), count: 64)
        super.init()
    }

    private var ctx: UnsafeMutableRawPointer?
    private var onEncoded: VdsEncodedCallback?
    private var onRawTap: VdsRawTapCallback?
    private var onVision: VdsVisionCallback?

    private var hotplugCtx: UnsafeMutableRawPointer?
    private var onHotplug: VdsHotplugCallback?
    private var observersRegistered = false

    private static let cocoJoints: [VNHumanBodyPoseObservation.JointName] = [
        .nose, .leftEye, .rightEye, .leftEar, .rightEar,
        .leftShoulder, .rightShoulder, .leftElbow, .rightElbow,
        .leftWrist, .rightWrist, .leftHip, .rightHip,
        .leftKnee, .rightKnee, .leftAnkle, .rightAnkle
    ]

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

    func setVisionEnabled(_ enabled: Bool) {
        visionStateLock.lock()
        visionEnabled = enabled
        visionStateLock.unlock()
    }

    func setRawTapEnabled(_ enabled: Bool) {
        rawTapStateLock.lock()
        rawTapEnabled = enabled
        rawTapStateLock.unlock()
    }

    func registerHotplug(ctx: UnsafeMutableRawPointer?, cb: VdsHotplugCallback?) {
        self.hotplugCtx = ctx
        self.onHotplug = cb
        if !observersRegistered {
            observersRegistered = true
            let nc = NotificationCenter.default
            nc.addObserver(forName: AVCaptureDevice.wasConnectedNotification, object: nil, queue: nil) { [weak self] _ in
                guard let self, let cb = self.onHotplug else { return }
                cb(self.hotplugCtx, true)
            }
            nc.addObserver(forName: AVCaptureDevice.wasDisconnectedNotification, object: nil, queue: nil) { [weak self] _ in
                guard let self, let cb = self.onHotplug else { return }
                cb(self.hotplugCtx, false)
            }
        }
    }

    func start(
        uniqueID: String, width: UInt32, height: UInt32, fps: UInt32,
        bitrate: UInt32, gop: UInt32, rawStride: UInt32,
        ctx: UnsafeMutableRawPointer?, encCb: VdsEncodedCallback?, rawCb: VdsRawTapCallback?, visCb: VdsVisionCallback?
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
        self.onVision = visCb
        self.seq = 0
        self.rawCapCount = 0
        self.nextAllowedPtsUs = -1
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
        visionQueue.sync {}
        if let vt = vtSession {
            VTCompressionSessionCompleteFrames(vt, untilPresentationTimeStamp: .invalid)
            VTCompressionSessionInvalidate(vt)
            vtSession = nil
        }
        ctx = nil
        onEncoded = nil
        onRawTap = nil
        onVision = nil
        rawTapBuffer.removeAll(keepingCapacity: false)
        scratchAvcc.removeAll(keepingCapacity: false)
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
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_MaxFrameDelayCount, value: NSNumber(value: 1))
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
        let jitterTolUs = minStepUs * 35 / 100
        if nextAllowedPtsUs < 0 {
            nextAllowedPtsUs = ptsUs + minStepUs
        } else if ptsUs + jitterTolUs < nextAllowedPtsUs {
            return
        } else if (ptsUs - nextAllowedPtsUs) > minStepUs * 3 {
            nextAllowedPtsUs = ptsUs + minStepUs
        } else {
            nextAllowedPtsUs = max(nextAllowedPtsUs + minStepUs, ptsUs + minStepUs - jitterTolUs)
        }
        seq += 1

        let (luma, hash) = sampleLumaAndHash(pb)

        let wantIdr = forceNextIdr || (seq % UInt64(gopFrames) == 1)
        if wantIdr {
            forceNextIdr = false
        }

        let slot = metaRing.advanced(by: Int(seq & 63))
        slot.pointee = EncodedFrameMeta(seq: seq, ptsUs: ptsUs, luma: luma, hash: hash)

        let encStatus = VTCompressionSessionEncodeFrame(
            vt, imageBuffer: pb, presentationTimeStamp: pts,
            duration: CMTime(value: 1, timescale: Int32(max(1, targetFps))),
            frameProperties: wantIdr ? Self.forceKeyFrameProps : nil,
            sourceFrameRefcon: slot, infoFlagsOut: nil
        )
        if encStatus != noErr {
            return
        }

        let stride = max(UInt64(1), UInt64(rawTapStride))
        if rawTapStride > 0, let rawCb = onRawTap, (seq % stride == 0) {
            scheduleDownscaledRawTap(pb: pb, seq: seq, ptsUs: ptsUs, luma: luma, cb: rawCb)
        }

        if let visCb = onVision, (seq % max(UInt64(3), stride) == 0) {
            visionStateLock.lock()
            let wantVision = visionEnabled
            visionStateLock.unlock()
            if wantVision {
                scheduleVisionDetection(pb: pb, seq: seq, cb: visCb)
            }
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
        if !rawTapEnabled || rawTapBusy {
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
            let needed = tw * th * 4
            if self.rawTapBuffer.count != needed {
                self.rawTapBuffer = [UInt8](repeating: 0, count: needed)
            }
            let img = CIImage(cvPixelBuffer: pb)
            let sx = CGFloat(tw) / max(1.0, img.extent.width)
            let sy = CGFloat(th) / max(1.0, img.extent.height)
            let scaled = img.transformed(by: CGAffineTransform(scaleX: sx, y: sy))
            self.ciContext.render(
                scaled, toBitmap: &self.rawTapBuffer, rowBytes: tw * 4,
                bounds: CGRect(x: 0, y: 0, width: tw, height: th),
                format: .RGBA8, colorSpace: Self.deviceColorSpace
            )
            self.rawTapBuffer.withUnsafeBufferPointer { ptr in
                cb(currentCtx, seq, ptsUs, UInt32(tw), UInt32(th), ptr.baseAddress, UInt32(self.rawTapBuffer.count), luma)
            }
        }
    }

    private func scheduleVisionDetection(pb: CVPixelBuffer, seq: UInt64, cb: VdsVisionCallback) {
        visionStateLock.lock()
        if visionBusy {
            visionStateLock.unlock()
            return
        }
        visionBusy = true
        visionStateLock.unlock()

        visionQueue.async { [weak self] in
            guard let self else { return }
            defer {
                self.visionStateLock.lock()
                self.visionBusy = false
                self.visionStateLock.unlock()
            }
            guard let currentCtx = self.ctx else { return }

            let poseReq = self.visionPoseReq
            let rectReq = self.visionRectReq
            let handler = VNImageRequestHandler(cvPixelBuffer: pb, orientation: .up, options: [:])
            do {
                try handler.perform([poseReq, rectReq])
            } catch {
                return
            }

            var boxes: [[String: Any]] = []
            if let rects = rectReq.results {
                for r in rects {
                    let b = r.boundingBox
                    boxes.append([
                        "label": "person",
                        "confidence": r.confidence,
                        "x": Double(b.origin.x),
                        "y": Double(1.0 - b.origin.y - b.size.height),
                        "w": Double(b.size.width),
                        "h": Double(b.size.height),
                        "color": "#22c55e"
                    ])
                }
            }

            var skeletons: [[String: Any]] = []
            if let poses = poseReq.results {
                for (idx, obs) in poses.enumerated() {
                    guard let pts = try? obs.recognizedPoints(.all) else { continue }
                    var kps: [[Double]] = []
                    for jn in Self.cocoJoints {
                        if let pt = pts[jn] {
                            kps.append([Double(pt.location.x), Double(1.0 - pt.location.y), Double(pt.confidence)])
                        } else {
                            kps.append([0.0, 0.0, 0.0])
                        }
                    }
                    skeletons.append([
                        "id": idx + 1,
                        "keypoints": kps
                    ])
                }
            }

            if boxes.isEmpty && skeletons.isEmpty {
                return
            }

            let payload: [String: Any] = [
                "source_plugin": "vision_ane",
                "boxes": boxes,
                "skeletons": skeletons
            ]
            guard let data = try? JSONSerialization.data(withJSONObject: payload) else { return }
            data.withUnsafeBytes { buf in
                if let base = buf.baseAddress?.assumingMemoryBound(to: UInt8.self) {
                    cb(currentCtx, seq, base, UInt32(data.count))
                }
            }
        }
    }

    fileprivate func handleEncoded(status: OSStatus, refcon: UnsafeMutableRawPointer?, sampleBuffer: CMSampleBuffer?) {
        guard let refcon else { return }
        let meta = refcon.assumingMemoryBound(to: EncodedFrameMeta.self).pointee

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
        var spsPtr: UnsafePointer<UInt8>?
        var spsLen = 0
        var ppsPtr: UnsafePointer<UInt8>?
        var ppsLen = 0
        if let fmt = CMSampleBufferGetFormatDescription(sb) {
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                fmt, parameterSetIndex: 0, parameterSetPointerOut: &spsPtr,
                parameterSetSizeOut: &spsLen, parameterSetCountOut: nil, nalUnitHeaderLengthOut: &naluLenSize
            )
            if isKeyframe {
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    fmt, parameterSetIndex: 1, parameterSetPointerOut: &ppsPtr,
                    parameterSetSizeOut: &ppsLen, parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil
                )
            } else {
                spsPtr = nil
                spsLen = 0
            }
        }

        var totalLen = 0
        var lenAtOffset = 0
        var dataPtr: UnsafeMutablePointer<CChar>?
        let dpErr = CMBlockBufferGetDataPointer(
            block,
            atOffset: 0,
            lengthAtOffsetOut: &lenAtOffset,
            totalLengthOut: &totalLen,
            dataPointerOut: &dataPtr
        )
        guard totalLen > 0 else { return }

        if dpErr == kCMBlockBufferNoErr, lenAtOffset >= totalLen, let rawPtr = dataPtr {
            let avccPtr = UnsafeRawPointer(rawPtr).assumingMemoryBound(to: UInt8.self)
            encCb(
                self.ctx, meta.seq, meta.ptsUs, isKeyframe, targetWidth, targetHeight, UInt8(clamping: naluLenSize),
                avccPtr, UInt32(totalLen),
                spsPtr, UInt32(spsLen),
                ppsPtr, UInt32(ppsLen),
                meta.luma, meta.hash
            )
            return
        }

        if scratchAvcc.count < totalLen {
            scratchAvcc = [UInt8](repeating: 0, count: totalLen)
        }
        let copyErr = scratchAvcc.withUnsafeMutableBytes { dst in
            CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: totalLen, destination: dst.baseAddress!)
        }
        guard copyErr == kCMBlockBufferNoErr else { return }

        scratchAvcc.withUnsafeBufferPointer { buf in
            encCb(
                self.ctx, meta.seq, meta.ptsUs, isKeyframe, targetWidth, targetHeight, UInt8(clamping: naluLenSize),
                buf.baseAddress, UInt32(totalLen),
                spsPtr, UInt32(spsLen),
                ppsPtr, UInt32(ppsLen),
                meta.luma, meta.hash
            )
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
    on_vision: VdsVisionCallback?,
    out_name_buf: UnsafeMutablePointer<CChar>?, out_name_cap: Int32
) -> Bool {
    guard let device_unique_id, let uid = String(validatingUTF8: device_unique_id) else { return false }
    guard let name = CaptureController.shared.start(
        uniqueID: uid, width: width, height: height, fps: fps,
        bitrate: bitrate_bps, gop: gop_frames, rawStride: raw_tap_stride,
        ctx: ctx, encCb: on_encoded, rawCb: on_raw_tap, visCb: on_vision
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

@_cdecl("vds_set_vision_enabled")
public func vds_set_vision_enabled(enabled: Bool) { CaptureController.shared.setVisionEnabled(enabled) }

@_cdecl("vds_set_raw_tap_enabled")
public func vds_set_raw_tap_enabled(enabled: Bool) { CaptureController.shared.setRawTapEnabled(enabled) }

@_cdecl("vds_set_hotplug_callback")
public func vds_set_hotplug_callback(ctx: UnsafeMutableRawPointer?, cb: VdsHotplugCallback?) {
    CaptureController.shared.registerHotplug(ctx: ctx, cb: cb)
}

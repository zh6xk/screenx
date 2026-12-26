package io.screenx.mirror

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.graphics.drawable.Icon
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.hardware.usb.UsbAccessory
import android.hardware.usb.UsbManager
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.util.DisplayMetrics
import android.view.Display
import android.view.Surface
import org.json.JSONObject
import java.io.FileInputStream
import java.io.FileOutputStream
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.roundToInt

class MirrorService : Service() {
    companion object {
        const val ACTION_START = "io.screenx.mirror.START"
        const val ACTION_STOP = "io.screenx.mirror.STOP"
        const val EXTRA_RESULT_CODE = "result_code"
        const val EXTRA_DATA = "data"
        const val EXTRA_USE_HEVC = "use_hevc"
        const val EXTRA_CAPTURE_AUDIO = "capture_audio"
        const val EXTRA_BITRATE_MBPS = "bitrate_mbps"
        const val EXTRA_WIDTH = "display_width"
        const val EXTRA_HEIGHT = "display_height"
        const val EXTRA_DPI = "display_dpi"
        private const val CHANNEL_ID = "screenx_mirror"
        private const val NOTIF_ID = 1001

        val isRunning = AtomicBoolean(false)
    }

    private data class EncoderSession(
        val codec: MediaCodec,
        val surface: Surface,
        val mime: String,
        val codecByte: Byte,
        val width: Int,
        val height: Int,
        val fps: Int,
        val bitrateBps: Int,
    )

    private val mainHandler = Handler(Looper.getMainLooper())
    private val running = AtomicBoolean(false)
    private var detachRegistered = false

    @Volatile private var pfd: ParcelFileDescriptor? = null
    @Volatile private var outStream: FileOutputStream? = null
    @Volatile private var inStream: FileInputStream? = null
    @Volatile private var projection: MediaProjection? = null
    @Volatile private var virtualDisplay: VirtualDisplay? = null
    @Volatile private var codec: MediaCodec? = null
    @Volatile private var encoderSurface: Surface? = null
    @Volatile private var audioRecord: AudioRecord? = null
    @Volatile private var videoThread: Thread? = null
    @Volatile private var audioThread: Thread? = null
    @Volatile private var cmdThread: Thread? = null

    private val detachReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            if (intent.action != UsbManager.ACTION_USB_ACCESSORY_DETACHED) return
            val acc: UsbAccessory? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                intent.getParcelableExtra(UsbManager.EXTRA_ACCESSORY, UsbAccessory::class.java)
            } else {
                @Suppress("DEPRECATION")
                intent.getParcelableExtra(UsbManager.EXTRA_ACCESSORY)
            }
            if (acc != null && !(acc.manufacturer == "ScreenX" && acc.model == "ScreenX Mirror")) {
                return
            }
            if (running.get()) {
                CrashLog.record(this@MirrorService, "INFO", "USB accessory detached; stopping mirror")
                stopMirror()
                CrashLog.setStatus(this@MirrorService, "Kabel USB terputus")
                stopForegroundCompat()
                stopSelf()
            }
        }
    }

    override fun onCreate() {
        super.onCreate()
        CrashLog.installUncaughtHandler(this)
        registerDetachReceiver()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun registerDetachReceiver() {
        if (detachRegistered) return
        val filter = IntentFilter(UsbManager.ACTION_USB_ACCESSORY_DETACHED)
        runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                registerReceiver(detachReceiver, filter, Context.RECEIVER_NOT_EXPORTED)
            } else {
                @Suppress("UnspecifiedRegisterReceiverFlag")
                registerReceiver(detachReceiver, filter)
            }
            detachRegistered = true
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            CrashLog.record(this, "INFO", "ACTION_STOP received")
            stopMirror()
            CrashLog.setStatus(this, "Berhenti")
            stopForegroundCompat()
            stopSelf()
            return START_NOT_STICKY
        }

        if (intent?.action != ACTION_START) {
            return START_NOT_STICKY
        }

        // Satisfy Android 14/15/16 startForeground contract immediately on ACTION_START.
        if (!startForegroundCompat("Menyiapkan USB mirror...")) {
            stopSelf()
            return START_NOT_STICKY
        }

        if (running.get()) {
            CrashLog.record(this, "WARN", "Session already active; ignoring duplicate ACTION_START")
            return START_NOT_STICKY
        }

        val resultCode = intent.getIntExtra(EXTRA_RESULT_CODE, 0)
        val data: Intent? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            intent.getParcelableExtra(EXTRA_DATA, Intent::class.java)
        } else {
            @Suppress("DEPRECATION")
            intent.getParcelableExtra(EXTRA_DATA)
        }
        val useHevc = intent.getBooleanExtra(EXTRA_USE_HEVC, false)
        val captureAudio = intent.getBooleanExtra(EXTRA_CAPTURE_AUDIO, true)
        val bitrateMbps = intent.getIntExtra(EXTRA_BITRATE_MBPS, 20).coerceIn(4, 60)
        val reqWidth = intent.getIntExtra(EXTRA_WIDTH, 0)
        val reqHeight = intent.getIntExtra(EXTRA_HEIGHT, 0)
        val reqDpi = intent.getIntExtra(EXTRA_DPI, 0)

        if (data == null) {
            failAndStop("Missing MediaProjection consent intent")
            return START_NOT_STICKY
        }

        // 1. Validate & open USB Accessory safely.
        val usbManager = getSystemService(Context.USB_SERVICE) as UsbManager
        val accessory: UsbAccessory? = try {
            usbManager.accessoryList?.firstOrNull {
                it.manufacturer == "ScreenX" && it.model == "ScreenX Mirror"
            }
        } catch (t: Throwable) {
            failAndStop("Gagal membaca aksesori USB", t)
            return START_NOT_STICKY
        }
        if (accessory == null) {
            failAndStop("Aksesori USB ScreenX tidak terdeteksi")
            return START_NOT_STICKY
        }
        if (!usbManager.hasPermission(accessory)) {
            failAndStop("Izin aksesori USB belum diberikan")
            return START_NOT_STICKY
        }

        val opened = try {
            usbManager.openAccessory(accessory)
        } catch (t: Throwable) {
            failAndStop("openAccessory() gagal", t)
            return START_NOT_STICKY
        }
        if (opened == null) {
            failAndStop("openAccessory() null — coba cabut & colok ulang kabel USB")
            return START_NOT_STICKY
        }

        val out = FileOutputStream(opened.fileDescriptor)
        val inp = FileInputStream(opened.fileDescriptor)
        pfd = opened
        outStream = out
        inStream = inp
        CrashLog.record(this, "INFO", "USB Accessory opened (${accessory.manufacturer} / ${accessory.model})")

        // 2. Acquire MediaProjection & register callback BEFORE createVirtualDisplay().
        val proj = try {
            val mpm = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
            mpm.getMediaProjection(resultCode, data)
        } catch (t: Throwable) {
            failAndStop("getMediaProjection() gagal", t)
            return START_NOT_STICKY
        }
        if (proj == null) {
            failAndStop("getMediaProjection() null")
            return START_NOT_STICKY
        }
        projection = proj

        try {
            proj.registerCallback(object : MediaProjection.Callback() {
                override fun onStop() {
                    CrashLog.record(this@MirrorService, "INFO", "MediaProjection stopped by system/user")
                    stopMirror()
                    CrashLog.setStatus(this@MirrorService, "Berhenti")
                    stopForegroundCompat()
                    stopSelf()
                }
            }, mainHandler)
        } catch (t: Throwable) {
            failAndStop("projection.registerCallback() gagal", t)
            return START_NOT_STICKY
        }

        // 3. Resolve raw display dimensions.
        val (dispW, dispH, dispDpi) = resolveDisplaySize(reqWidth, reqHeight, reqDpi)
        CrashLog.record(
            this,
            "INFO",
            "Starting stream: raw=${dispW}x${dispH}@${dispDpi}dpi, hevc=$useHevc, bitrate=${bitrateMbps}Mbps, audio=$captureAudio"
        )

        // 4. Negotiate hardware video encoder with alignment + resolution/codec fallbacks.
        val session = try {
            createEncoderWithFallback(dispW, dispH, useHevc, bitrateMbps * 1_000_000)
        } catch (t: Throwable) {
            failAndStop("Gagal inisialisasi encoder video", t)
            return START_NOT_STICKY
        }
        codec = session.codec
        encoderSurface = session.surface
        CrashLog.record(
            this,
            "INFO",
            "Encoder ready: ${session.codec.name} (${session.mime}) ${session.width}x${session.height}@${session.fps}fps ${session.bitrateBps / 1_000_000}Mbps"
        )

        // 5. Create VirtualDisplay ONCE per MediaProjection instance (Android 14+ rule).
        try {
            virtualDisplay = proj.createVirtualDisplay(
                "ScreenX-AOA",
                session.width,
                session.height,
                dispDpi,
                DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                session.surface,
                null,
                mainHandler
            )
        } catch (t: Throwable) {
            failAndStop("createVirtualDisplay() gagal", t)
            return START_NOT_STICKY
        }

        running.set(true)
        isRunning.set(true)
        val codecLabel = if (session.codecByte == AoaProtocol.CODEC_HEVC) "HEVC" else "H.264"
        val statusText = "Streaming $codecLabel ${session.width}×${session.height}@${session.fps}fps"
        startForegroundCompat(statusText)
        CrashLog.setStatus(this, statusText)
        startWorkerThreads(out, inp, proj, session, captureAudio)
        return START_NOT_STICKY
    }

    private fun startForegroundCompat(contentText: String): Boolean {
        return try {
            ensureNotificationChannel()
            val openAppPi = PendingIntent.getActivity(
                this,
                0,
                Intent(this, MainActivity::class.java),
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
            )
            val stopPi = PendingIntent.getService(
                this,
                1,
                Intent(this, MirrorService::class.java).apply { action = ACTION_STOP },
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
            )
            val stopAction = Notification.Action.Builder(
                Icon.createWithResource(this, android.R.drawable.ic_menu_close_clear_cancel),
                "Stop",
                stopPi
            ).build()
            val notif = Notification.Builder(this, CHANNEL_ID)
                .setContentTitle("ScreenX")
                .setContentText(contentText)
                .setSmallIcon(android.R.drawable.stat_notify_sync)
                .setContentIntent(openAppPi)
                .addAction(stopAction)
                .setOngoing(true)
                .build()
            startForeground(
                NOTIF_ID,
                notif,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION
            )
            true
        } catch (t: Throwable) {
            CrashLog.record(this, "ERROR", "startForeground() failed", t)
            CrashLog.setStatus(this, "Foreground service error: ${t.javaClass.simpleName}: ${t.message}")
            false
        }
    }

    private fun stopForegroundCompat() {
        runCatching {
            stopForeground(STOP_FOREGROUND_REMOVE)
        }
    }

    private fun failAndStop(reason: String, error: Throwable? = null) {
        CrashLog.record(this, "ERROR", reason, error)
        val shortErr = if (error != null) {
            "$reason: ${error.javaClass.simpleName}: ${error.message ?: ""}".trim()
        } else {
            reason
        }
        running.set(false)
        isRunning.set(false)
        releaseResources()
        CrashLog.setStatus(this, shortErr)
        stopForegroundCompat()
        stopSelf()
    }

    private fun resolveDisplaySize(reqW: Int, reqH: Int, reqDpi: Int): Triple<Int, Int, Int> {
        if (reqW >= 320 && reqH >= 320) {
            return Triple(reqW, reqH, reqDpi.coerceAtLeast(120))
        }
        return runCatching {
            val dm = getSystemService(Context.DISPLAY_SERVICE) as DisplayManager
            val display = dm.getDisplay(Display.DEFAULT_DISPLAY)
            val m = DisplayMetrics()
            if (display != null) {
                @Suppress("DEPRECATION")
                display.getRealMetrics(m)
                Triple(
                    m.widthPixels.coerceAtLeast(320),
                    m.heightPixels.coerceAtLeast(320),
                    m.densityDpi.coerceAtLeast(120)
                )
            } else {
                val r = resources.displayMetrics
                Triple(
                    r.widthPixels.coerceAtLeast(320),
                    r.heightPixels.coerceAtLeast(320),
                    r.densityDpi.coerceAtLeast(120)
                )
            }
        }.getOrElse {
            Triple(1080, 1920, 420)
        }
    }

    private fun alignDown(value: Int, alignment: Int): Int {
        val raw = if (alignment > 0) alignment else 2
        val step = if (raw < 16 && 16 % raw == 0) 16 else raw
        return ((value / step) * step).coerceAtLeast(step)
    }

    private fun scaleToMaxSide(rawW: Int, rawH: Int, maxSide: Int): Pair<Int, Int> {
        val longest = maxOf(rawW, rawH)
        if (longest <= maxSide) return rawW to rawH
        val scale = maxSide.toDouble() / longest.toDouble()
        return (rawW * scale).roundToInt() to (rawH * scale).roundToInt()
    }

    private fun createEncoderWithFallback(
        rawW: Int,
        rawH: Int,
        preferHevc: Boolean,
        targetBitrateBps: Int
    ): EncoderSession {
        val mimes = if (preferHevc) {
            listOf(MediaFormat.MIMETYPE_VIDEO_HEVC, MediaFormat.MIMETYPE_VIDEO_AVC)
        } else {
            listOf(MediaFormat.MIMETYPE_VIDEO_AVC, MediaFormat.MIMETYPE_VIDEO_HEVC)
        }
        val maxSides = listOf(2560, 1920, 1280, 960)
        val fpsCandidates = listOf(60, 30)
        var lastErr: Throwable? = null

        for (mime in mimes) {
            val codecByte = if (mime == MediaFormat.MIMETYPE_VIDEO_HEVC) {
                AoaProtocol.CODEC_HEVC
            } else {
                AoaProtocol.CODEC_H264
            }
            for (maxSide in maxSides) {
                val (scaledW, scaledH) = scaleToMaxSide(rawW, rawH, maxSide)
                for (fps in fpsCandidates) {
                    var enc: MediaCodec? = null
                    var surf: Surface? = null
                    try {
                        enc = MediaCodec.createEncoderByType(mime)
                        val caps = runCatching { enc.codecInfo.getCapabilitiesForType(mime) }.getOrNull()
                        val vcaps = caps?.videoCapabilities
                        val wAlign = vcaps?.widthAlignment ?: 16
                        val hAlign = vcaps?.heightAlignment ?: 16
                        val w = alignDown(scaledW, wAlign)
                        val h = alignDown(scaledH, hAlign)
                        if (w < 320 || h < 320) {
                            enc.release()
                            continue
                        }
                        if (vcaps != null) {
                            val sizeOk = runCatching { vcaps.isSizeSupported(w, h) }.getOrDefault(true)
                            if (!sizeOk) {
                                CrashLog.record(this, "INFO", "Skip unsupported size ${w}x${h} for $mime")
                                enc.release()
                                continue
                            }
                            val rateOk = runCatching { vcaps.areSizeAndRateSupported(w, h, fps.toDouble()) }
                                .getOrDefault(true)
                            if (!rateOk && fps > 30) {
                                CrashLog.record(this, "INFO", "Skip ${w}x${h}@${fps}fps for $mime (unsupported rate)")
                                enc.release()
                                continue
                            }
                        }

                        val bitrate = vcaps?.bitrateRange?.clamp(targetBitrateBps) ?: targetBitrateBps
                        val format = tryConfigureEncoder(enc, caps, mime, w, h, fps, bitrate)
                        surf = enc.createInputSurface()
                        enc.start()
                        return EncoderSession(
                            codec = enc,
                            surface = surf,
                            mime = format.getString(MediaFormat.KEY_MIME) ?: mime,
                            codecByte = codecByte,
                            width = w,
                            height = h,
                            fps = fps,
                            bitrateBps = bitrate
                        )
                    } catch (t: Throwable) {
                        lastErr = t
                        CrashLog.record(
                            this,
                            "WARN",
                            "Encoder attempt failed: $mime maxSide=$maxSide fps=$fps: ${t.javaClass.simpleName}: ${t.message}"
                        )
                        runCatching { surf?.release() }
                        runCatching { enc?.release() }
                    }
                }
            }
        }
        throw lastErr ?: IllegalStateException("No compatible H.264/HEVC encoder found")
    }

    private fun tryConfigureEncoder(
        enc: MediaCodec,
        caps: MediaCodecInfo.CodecCapabilities?,
        mime: String,
        width: Int,
        height: Int,
        fps: Int,
        bitrateBps: Int
    ): MediaFormat {
        val fullFormat = MediaFormat.createVideoFormat(mime, width, height).apply {
            setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
            setInteger(MediaFormat.KEY_BIT_RATE, bitrateBps)
            setInteger(MediaFormat.KEY_FRAME_RATE, fps)
            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1)
            setInteger(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 100_000)
            val encCaps = caps?.encoderCapabilities
            if (encCaps != null) {
                when {
                    encCaps.isBitrateModeSupported(MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR) ->
                        setInteger(MediaFormat.KEY_BITRATE_MODE, MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR)
                    encCaps.isBitrateModeSupported(MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR) ->
                        setInteger(MediaFormat.KEY_BITRATE_MODE, MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR)
                }
            }
        }
        return try {
            enc.configure(fullFormat, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            fullFormat
        } catch (firstErr: Throwable) {
            CrashLog.record(
                this,
                "WARN",
                "Retrying $mime ${width}x${height}@${fps} with minimal MediaFormat: ${firstErr.message}"
            )
            runCatching { enc.reset() }
            val minFormat = MediaFormat.createVideoFormat(mime, width, height).apply {
                setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                setInteger(MediaFormat.KEY_BIT_RATE, bitrateBps)
                setInteger(MediaFormat.KEY_FRAME_RATE, fps)
                setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1)
            }
            enc.configure(minFormat, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            minFormat
        }
    }

    private fun startWorkerThreads(
        out: FileOutputStream,
        inp: FileInputStream,
        proj: MediaProjection,
        session: EncoderSession,
        captureAudio: Boolean
    ) {
        val enc = session.codec
        val codecByte = session.codecByte

        videoThread = Thread({
            val hello = JSONObject().apply {
                put("name", Build.MODEL)
                put("model", Build.DEVICE)
                put("android_version", Build.VERSION.RELEASE)
                put("width", session.width)
                put("height", session.height)
                put("refresh_hz", session.fps)
                put("codec", if (codecByte == AoaProtocol.CODEC_HEVC) "hevc" else "h264")
            }.toString().toByteArray(Charsets.UTF_8)

            try {
                AoaProtocol.writeFrame(out, AoaProtocol.KIND_HELLO, 0, codecByte, 0, hello)
                CrashLog.record(this, "INFO", "Sent HELLO (${hello.size}B) over AOA USB")
            } catch (t: Throwable) {
                CrashLog.record(this, "ERROR", "Failed to write HELLO over USB", t)
                if (running.get()) {
                    mainHandler.post { failAndStop("USB write error on HELLO", t) }
                }
                return@Thread
            }

            val info = MediaCodec.BufferInfo()
            var frameBuf = ByteArray(128 * 1024)
            var frameCount = 0L
            while (running.get()) {
                val idx = try {
                    enc.dequeueOutputBuffer(info, 25_000)
                } catch (t: Throwable) {
                    if (running.get()) {
                        CrashLog.record(this, "ERROR", "dequeueOutputBuffer failed", t)
                    }
                    break
                }
                if (idx >= 0) {
                    try {
                        val buf = enc.getOutputBuffer(idx)
                        if (buf != null && info.size > 0) {
                            if (info.size > frameBuf.size) {
                                frameBuf = ByteArray(maxOf(info.size, frameBuf.size * 2))
                            }
                            buf.position(info.offset)
                            buf.limit(info.offset + info.size)
                            buf.get(frameBuf, 0, info.size)
                            val isConfig = (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0
                            val isKey = (info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0
                            val kind = if (isConfig) AoaProtocol.KIND_VIDEO_CONFIG else AoaProtocol.KIND_VIDEO_FRAME
                            val flags = if (isKey) AoaProtocol.FLAG_KEYFRAME else 0
                            AoaProtocol.writeFrame(
                                out,
                                kind,
                                flags.toByte(),
                                codecByte,
                                (info.presentationTimeUs and 0xFFFF_FFFFL).toInt(),
                                frameBuf,
                                info.size
                            )
                            frameCount++
                            if (frameCount == 1L) {
                                CrashLog.record(this, "INFO", "First encoded packet sent (${info.size}B, config=$isConfig, key=$isKey)")
                            }
                        }
                    } catch (t: Throwable) {
                        if (running.get()) {
                            CrashLog.record(this, "ERROR", "Video USB send failed", t)
                            mainHandler.post { failAndStop("Koneksi video USB terputus", t) }
                        }
                        break
                    } finally {
                        runCatching { enc.releaseOutputBuffer(idx, false) }
                    }
                }
            }
        }, "screenx-aoa-video").apply { start() }

        // Internal game/media audio capture (48 kHz stereo s16le PCM) with reusable chunk buffer.
        if (captureAudio) {
            val hasRecordAudio = checkSelfPermission(Manifest.permission.RECORD_AUDIO) ==
                PackageManager.PERMISSION_GRANTED
            if (!hasRecordAudio) {
                CrashLog.record(this, "INFO", "RECORD_AUDIO not granted; continuing video-only")
            } else {
                try {
                    val captureCfg = AudioPlaybackCaptureConfiguration.Builder(proj)
                        .addMatchingUsage(AudioAttributes.USAGE_GAME)
                        .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
                        .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
                        .build()
                    val sampleRate = 48_000
                    val minBuf = AudioRecord.getMinBufferSize(
                        sampleRate,
                        AudioFormat.CHANNEL_IN_STEREO,
                        AudioFormat.ENCODING_PCM_16BIT
                    ).coerceAtLeast(4096)
                    val rec = AudioRecord.Builder()
                        .setAudioFormat(
                            AudioFormat.Builder()
                                .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                                .setSampleRate(sampleRate)
                                .setChannelMask(AudioFormat.CHANNEL_IN_STEREO)
                                .build()
                        )
                        .setBufferSizeInBytes(minBuf * 2)
                        .setAudioPlaybackCaptureConfig(captureCfg)
                        .build()
                    if (rec.state == AudioRecord.STATE_INITIALIZED) {
                        rec.startRecording()
                        audioRecord = rec
                        CrashLog.record(this, "INFO", "Internal audio capture started (48 kHz stereo PCM)")
                        audioThread = Thread({
                            val chunk = ByteArray(1920 * 2) // ~10 ms @ 48 kHz stereo i16
                            while (running.get()) {
                                val n = rec.read(chunk, 0, chunk.size)
                                if (n > 0) {
                                    try {
                                        AoaProtocol.writeFrame(out, AoaProtocol.KIND_AUDIO_PCM, 0, 0, 0, chunk, n)
                                    } catch (t: Throwable) {
                                        if (running.get()) {
                                            CrashLog.record(this, "WARN", "Audio USB send stopped: ${t.message}")
                                        }
                                        break
                                    }
                                }
                            }
                        }, "screenx-aoa-audio").apply { start() }
                    } else {
                        rec.release()
                        CrashLog.record(this, "WARN", "AudioRecord failed to initialize; video-only")
                    }
                } catch (t: Throwable) {
                    CrashLog.record(this, "WARN", "Audio capture disabled: ${t.javaClass.simpleName}: ${t.message}")
                }
            }
        }

        cmdThread = Thread({
            val reader = AoaProtocol.HostCommandReader(inp)
            while (running.get()) {
                val cmd = try {
                    reader.readNext()
                } catch (t: Throwable) {
                    if (running.get()) {
                        CrashLog.record(this, "WARN", "Host command reader stopped: ${t.message}")
                    }
                    break
                } ?: break
                when (cmd.kind) {
                    AoaProtocol.KIND_REQUEST_KEYFRAME -> {
                        val b = Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0) }
                        runCatching { codec?.setParameters(b) }
                    }
                    AoaProtocol.KIND_STOP -> {
                        CrashLog.record(this, "INFO", "PC sent STOP command")
                        mainHandler.post {
                            stopMirror()
                            CrashLog.setStatus(this, "Dihentikan oleh PC")
                            stopForegroundCompat()
                            stopSelf()
                        }
                        break
                    }
                    AoaProtocol.KIND_PING -> {
                        runCatching { AoaProtocol.writeFrame(out, AoaProtocol.KIND_KEEPALIVE, 0, 0, 0, ByteArray(0)) }
                    }
                }
            }
        }, "screenx-aoa-cmd").apply { start() }
    }

    private fun stopMirror() {
        running.set(false)
        isRunning.set(false)
        releaseResources()
    }

    private fun releaseResources() {
        runCatching { virtualDisplay?.release() }
        virtualDisplay = null
        runCatching { codec?.stop() }
        runCatching { codec?.release() }
        codec = null
        runCatching { encoderSurface?.release() }
        encoderSurface = null
        runCatching { audioRecord?.stop() }
        runCatching { audioRecord?.release() }
        audioRecord = null
        runCatching { projection?.stop() }
        projection = null
        runCatching { outStream?.close() }
        runCatching { inStream?.close() }
        runCatching { pfd?.close() }
        outStream = null
        inStream = null
        pfd = null
        videoThread = null
        audioThread = null
        cmdThread = null
    }

    private fun ensureNotificationChannel() {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        val ch = NotificationChannel(CHANNEL_ID, "ScreenX USB Mirror", NotificationManager.IMPORTANCE_LOW)
        nm.createNotificationChannel(ch)
    }

    override fun onDestroy() {
        if (detachRegistered) {
            runCatching { unregisterReceiver(detachReceiver) }
            detachRegistered = false
        }
        stopMirror()
        super.onDestroy()
    }
}

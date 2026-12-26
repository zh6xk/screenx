package io.screenx.mirror

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Context
import android.content.Intent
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
import android.os.IBinder
import android.os.ParcelFileDescriptor
import android.util.DisplayMetrics
import android.view.WindowManager
import org.json.JSONObject
import java.io.FileInputStream
import java.io.FileOutputStream
import java.util.concurrent.atomic.AtomicBoolean

class MirrorService : Service() {
    companion object {
        const val ACTION_START = "io.screenx.mirror.START"
        const val ACTION_STOP = "io.screenx.mirror.STOP"
        const val EXTRA_RESULT_CODE = "result_code"
        const val EXTRA_DATA = "data"
        const val EXTRA_USE_HEVC = "use_hevc"
        const val EXTRA_BITRATE_MBPS = "bitrate_mbps"
        private const val CHANNEL_ID = "screenx_mirror"
        private const val NOTIF_ID = 1001
    }

    private val running = AtomicBoolean(false)
    private var pfd: ParcelFileDescriptor? = null
    private var outStream: FileOutputStream? = null
    private var inStream: FileInputStream? = null
    private var projection: MediaProjection? = null
    private var virtualDisplay: VirtualDisplay? = null
    private var codec: MediaCodec? = null
    private var audioRecord: AudioRecord? = null
    private var videoThread: Thread? = null
    private var audioThread: Thread? = null
    private var cmdThread: Thread? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            stopMirror()
            stopSelf()
            return START_NOT_STICKY
        }

        if (intent?.action == ACTION_START && !running.get()) {
            ensureNotificationChannel()
            val notif = Notification.Builder(this, CHANNEL_ID)
                .setContentTitle("ScreenX USB Mirror")
                .setContentText("Mirroring screen & audio over USB (No Debugging)")
                .setSmallIcon(android.R.drawable.stat_notify_sync)
                .setOngoing(true)
                .build()
            startForeground(NOTIF_ID, notif)

            val resultCode = intent.getIntExtra(EXTRA_RESULT_CODE, 0)
            @Suppress("DEPRECATION")
            val data: Intent? = intent.getParcelableExtra(EXTRA_DATA)
            val useHevc = intent.getBooleanExtra(EXTRA_USE_HEVC, false)
            val bitrateMbps = intent.getIntExtra(EXTRA_BITRATE_MBPS, 20).coerceIn(4, 60)

            val usbManager = getSystemService(Context.USB_SERVICE) as UsbManager
            val accessory: UsbAccessory? = usbManager.accessoryList?.firstOrNull {
                it.manufacturer == "ScreenX" && it.model == "ScreenX Mirror"
            }
            if (accessory == null || data == null) {
                stopSelf()
                return START_NOT_STICKY
            }

            val opened = usbManager.openAccessory(accessory) ?: run {
                stopSelf()
                return START_NOT_STICKY
            }
            pfd = opened
            outStream = FileOutputStream(opened.fileDescriptor)
            inStream = FileInputStream(opened.fileDescriptor)

            val mpm = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
            projection = mpm.getMediaProjection(resultCode, data)
            projection?.registerCallback(object : MediaProjection.Callback() {
                override fun onStop() {
                    stopMirror()
                    stopSelf()
                }
            }, null)

            running.set(true)
            startStreaming(useHevc, bitrateMbps * 1_000_000)
        }
        return START_NOT_STICKY
    }

    private fun startStreaming(useHevc: Boolean, bitrateBps: Int) {
        val out = outStream ?: return
        val inp = inStream ?: return
        val proj = projection ?: return

        val wm = getSystemService(Context.WINDOW_SERVICE) as WindowManager
        val metrics = DisplayMetrics()
        @Suppress("DEPRECATION")
        wm.defaultDisplay.getRealMetrics(metrics)
        // Align dimensions to even integers for hardware encoders
        val width = (metrics.widthPixels and -2).coerceAtLeast(320)
        val height = (metrics.heightPixels and -2).coerceAtLeast(320)
        val dpi = metrics.densityDpi
        val mime = if (useHevc) MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC
        val codecByte = if (useHevc) AoaProtocol.CODEC_HEVC else AoaProtocol.CODEC_H264

        // Send HELLO metadata
        val hello = JSONObject().apply {
            put("name", Build.MODEL)
            put("model", Build.DEVICE)
            put("android_version", Build.VERSION.RELEASE)
            put("width", width)
            put("height", height)
            put("refresh_hz", 60)
            put("codec", if (useHevc) "hevc" else "h264")
        }.toString().toByteArray(Charsets.UTF_8)
        runCatching { AoaProtocol.writeFrame(out, AoaProtocol.KIND_HELLO, 0, codecByte, 0, hello) }

        val format = MediaFormat.createVideoFormat(mime, width, height).apply {
            setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
            setInteger(MediaFormat.KEY_BIT_RATE, bitrateBps)
            setInteger(MediaFormat.KEY_FRAME_RATE, 60)
            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1)
            setInteger(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 100_000)
        }
        val enc = MediaCodec.createEncoderByType(mime)
        enc.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        val surface = enc.createInputSurface()
        enc.start()
        codec = enc

        virtualDisplay = proj.createVirtualDisplay(
            "ScreenX-AOA",
            width,
            height,
            dpi,
            DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
            surface,
            null,
            null
        )

        videoThread = Thread({
            val info = MediaCodec.BufferInfo()
            while (running.get()) {
                val idx = try {
                    enc.dequeueOutputBuffer(info, 25_000)
                } catch (_: Throwable) {
                    break
                }
                if (idx >= 0) {
                    try {
                        val buf = enc.getOutputBuffer(idx)
                        if (buf != null && info.size > 0) {
                            val bytes = ByteArray(info.size)
                            buf.position(info.offset)
                            buf.limit(info.offset + info.size)
                            buf.get(bytes)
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
                                bytes
                            )
                        }
                    } catch (_: Throwable) {
                        break
                    } finally {
                        runCatching { enc.releaseOutputBuffer(idx, false) }
                    }
                }
            }
        }, "screenx-aoa-video").apply { start() }

        // Internal game/media audio capture (Android 10+ / API 29+) in 48 kHz stereo s16le PCM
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
            rec.startRecording()
            audioRecord = rec
            audioThread = Thread({
                val chunk = ByteArray(1920 * 2) // ~10 ms @ 48 kHz stereo i16
                while (running.get()) {
                    val n = rec.read(chunk, 0, chunk.size)
                    if (n > 0) {
                        try {
                            AoaProtocol.writeFrame(out, AoaProtocol.KIND_AUDIO_PCM, 0, 0, 0, chunk, n)
                        } catch (_: Throwable) {
                            break
                        }
                    }
                }
            }, "screenx-aoa-audio").apply { start() }
        } catch (_: Throwable) {
            // Audio capture optional if permission is denied
        }

        cmdThread = Thread({
            while (running.get()) {
                val cmd = AoaProtocol.readHostCommand(inp) ?: break
                when (cmd.kind) {
                    AoaProtocol.KIND_REQUEST_KEYFRAME -> {
                        val b = Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0) }
                        runCatching { enc.setParameters(b) }
                    }
                    AoaProtocol.KIND_STOP -> {
                        stopMirror()
                        stopSelf()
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
        if (!running.getAndSet(false)) return
        runCatching { virtualDisplay?.release() }
        virtualDisplay = null
        runCatching { codec?.stop(); codec?.release() }
        codec = null
        runCatching { audioRecord?.stop(); audioRecord?.release() }
        audioRecord = null
        runCatching { projection?.stop() }
        projection = null
        runCatching { outStream?.close() }
        runCatching { inStream?.close() }
        runCatching { pfd?.close() }
        outStream = null
        inStream = null
        pfd = null
    }

    private fun ensureNotificationChannel() {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        val ch = NotificationChannel(CHANNEL_ID, "ScreenX USB Mirror", NotificationManager.IMPORTANCE_LOW)
        nm.createNotificationChannel(ch)
    }

    override fun onDestroy() {
        stopMirror()
        super.onDestroy()
    }
}

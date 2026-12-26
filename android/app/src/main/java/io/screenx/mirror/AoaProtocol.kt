package io.screenx.mirror

import java.io.InputStream
import java.io.OutputStream
import java.nio.ByteBuffer
import java.nio.ByteOrder

/**
 * Compact 16-byte `SXAM` wire protocol matching `src/usb_aoa.rs` byte-for-byte.
 * No USB debugging / no ADB required — runs directly over `UsbManager.openAccessory()`.
 */
object AoaProtocol {
    val MAGIC = byteArrayOf('S'.code.toByte(), 'X'.code.toByte(), 'A'.code.toByte(), 'M'.code.toByte())
    const val HEADER_LEN = 16

    // Phone -> Host
    const val KIND_HELLO: Byte = 0x01
    const val KIND_VIDEO_CONFIG: Byte = 0x02
    const val KIND_VIDEO_FRAME: Byte = 0x03
    const val KIND_AUDIO_PCM: Byte = 0x04
    const val KIND_ROTATION: Byte = 0x05
    const val KIND_KEEPALIVE: Byte = 0x06

    // Host -> Phone
    const val KIND_REQUEST_KEYFRAME: Byte = 0x81.toByte()
    const val KIND_SET_BITRATE: Byte = 0x82.toByte()
    const val KIND_STOP: Byte = 0x83.toByte()
    const val KIND_PING: Byte = 0x84.toByte()

    const val CODEC_H264: Byte = 0
    const val CODEC_HEVC: Byte = 1
    const val FLAG_KEYFRAME: Byte = 0x01

    private val writeLock = Any()

    fun writeFrame(
        out: OutputStream,
        kind: Byte,
        flags: Byte,
        codec: Byte,
        ptsUs: Int,
        payload: ByteArray,
        payloadLen: Int = payload.size
    ) {
        val header = ByteBuffer.allocate(HEADER_LEN).order(ByteOrder.LITTLE_ENDIAN)
        header.put(MAGIC)
        header.put(kind)
        header.put(flags)
        header.put(codec)
        header.put(0) // reserved
        header.putInt(payloadLen)
        header.putInt(ptsUs)

        synchronized(writeLock) {
            out.write(header.array(), 0, HEADER_LEN)
            if (payloadLen > 0) {
                out.write(payload, 0, payloadLen)
            }
            out.flush()
        }
    }

    data class HostCommand(val kind: Byte, val payload: ByteArray)

    fun readHostCommand(input: InputStream): HostCommand? {
        val header = ByteArray(HEADER_LEN)
        var got = 0
        while (got < HEADER_LEN) {
            val n = input.read(header, got, HEADER_LEN - got)
            if (n < 0) return null
            got += n
        }
        if (header[0] != MAGIC[0] || header[1] != MAGIC[1] || header[2] != MAGIC[2] || header[3] != MAGIC[3]) {
            return null
        }
        val kind = header[4]
        val len = ByteBuffer.wrap(header, 8, 4).order(ByteOrder.LITTLE_ENDIAN).int
        if (len < 0 || len > 64 * 1024) return null
        val payload = ByteArray(len)
        var pGot = 0
        while (pGot < len) {
            val n = input.read(payload, pGot, len - pGot)
            if (n < 0) return null
            pGot += n
        }
        return HostCommand(kind, payload)
    }
}

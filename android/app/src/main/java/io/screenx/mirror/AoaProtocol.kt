package io.screenx.mirror

import java.io.InputStream
import java.io.OutputStream

/**
 * Compact 16-byte `SXAM` wire protocol matching `src/usb_aoa.rs` byte-for-byte.
 * Uses reusable pre-allocated TX/RX buffers to avoid per-frame GC churn at 60+ fps.
 */
object AoaProtocol {
    val MAGIC = byteArrayOf('S'.code.toByte(), 'X'.code.toByte(), 'A'.code.toByte(), 'M'.code.toByte())
    const val HEADER_LEN = 16
    // Android Open Accessory gadget protocol packet buffers are up to 16,384 bytes.
    const val MAX_USB_CHUNK = 16 * 1024
    private const val MAX_CMD_PAYLOAD = 64 * 1024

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
    private val txChunkBuf = ByteArray(MAX_USB_CHUNK)

    private fun writeLeInt(buf: ByteArray, offset: Int, value: Int) {
        buf[offset] = (value and 0xFF).toByte()
        buf[offset + 1] = ((value ushr 8) and 0xFF).toByte()
        buf[offset + 2] = ((value ushr 16) and 0xFF).toByte()
        buf[offset + 3] = ((value ushr 24) and 0xFF).toByte()
    }

    private fun readLeInt(buf: ByteArray, offset: Int): Int {
        return (buf[offset].toInt() and 0xFF) or
            ((buf[offset + 1].toInt() and 0xFF) shl 8) or
            ((buf[offset + 2].toInt() and 0xFF) shl 16) or
            ((buf[offset + 3].toInt() and 0xFF) shl 24)
    }

    fun writeFrame(
        out: OutputStream,
        kind: Byte,
        flags: Byte,
        codec: Byte,
        ptsUs: Int,
        payload: ByteArray,
        payloadLen: Int = payload.size
    ) {
        val safeLen = payloadLen.coerceAtLeast(0).coerceAtMost(payload.size)
        synchronized(writeLock) {
            txChunkBuf[0] = MAGIC[0]
            txChunkBuf[1] = MAGIC[1]
            txChunkBuf[2] = MAGIC[2]
            txChunkBuf[3] = MAGIC[3]
            txChunkBuf[4] = kind
            txChunkBuf[5] = flags
            txChunkBuf[6] = codec
            txChunkBuf[7] = 0 // reserved
            writeLeInt(txChunkBuf, 8, safeLen)
            writeLeInt(txChunkBuf, 12, ptsUs)

            if (safeLen <= MAX_USB_CHUNK - HEADER_LEN) {
                if (safeLen > 0) {
                    System.arraycopy(payload, 0, txChunkBuf, HEADER_LEN, safeLen)
                }
                out.write(txChunkBuf, 0, HEADER_LEN + safeLen)
            } else {
                // Combine header with start of payload so first USB bulk transfer stays full-sized.
                val firstPayload = MAX_USB_CHUNK - HEADER_LEN
                System.arraycopy(payload, 0, txChunkBuf, HEADER_LEN, firstPayload)
                out.write(txChunkBuf, 0, MAX_USB_CHUNK)

                var offset = firstPayload
                while (offset < safeLen) {
                    val chunk = minOf(MAX_USB_CHUNK, safeLen - offset)
                    out.write(payload, offset, chunk)
                    offset += chunk
                }
            }
            out.flush()
        }
    }

    data class HostCommand(val kind: Byte, val payload: ByteArray)

    /**
     * Reads full 16 KB USB accessory transfers at once and parses coalesced/fragmented
     * `SXAM` host commands with magic resynchronization.
     */
    class HostCommandReader(private val input: InputStream) {
        private val transferBuf = ByteArray(MAX_USB_CHUNK)
        private var buf = ByteArray(MAX_USB_CHUNK * 2)
        private var pos = 0
        private var limit = 0

        private fun ensureSpace(extra: Int) {
            val remaining = limit - pos
            if (buf.size - limit >= extra) return
            if (pos > 0 && buf.size - remaining >= extra) {
                System.arraycopy(buf, pos, buf, 0, remaining)
                pos = 0
                limit = remaining
                return
            }
            val newSize = maxOf(buf.size * 2, remaining + extra)
            val next = ByteArray(newSize)
            if (remaining > 0) {
                System.arraycopy(buf, pos, next, 0, remaining)
            }
            buf = next
            pos = 0
            limit = remaining
        }

        private fun fill(): Boolean {
            val n = input.read(transferBuf, 0, transferBuf.size)
            if (n < 0) return false
            if (n == 0) return true
            ensureSpace(n)
            System.arraycopy(transferBuf, 0, buf, limit, n)
            limit += n
            return true
        }

        private fun isMagicAt(idx: Int): Boolean {
            return buf[idx] == MAGIC[0] &&
                buf[idx + 1] == MAGIC[1] &&
                buf[idx + 2] == MAGIC[2] &&
                buf[idx + 3] == MAGIC[3]
        }

        fun readNext(): HostCommand? {
            while (true) {
                if (limit - pos < HEADER_LEN) {
                    if (!fill()) return null
                    continue
                }
                if (!isMagicAt(pos)) {
                    var found = -1
                    var i = pos + 1
                    while (i <= limit - 4) {
                        if (isMagicAt(i)) {
                            found = i
                            break
                        }
                        i++
                    }
                    if (found >= 0) {
                        pos = found
                        continue
                    }
                    pos = maxOf(pos, limit - 3)
                    if (!fill()) return null
                    continue
                }

                val kind = buf[pos + 4]
                val len = readLeInt(buf, pos + 8)
                if (len < 0 || len > MAX_CMD_PAYLOAD) {
                    pos += 4
                    continue
                }

                val total = HEADER_LEN + len
                if (limit - pos < total) {
                    if (!fill()) return null
                    continue
                }

                val payload = if (len > 0) {
                    buf.copyOfRange(pos + HEADER_LEN, pos + total)
                } else {
                    ByteArray(0)
                }
                pos += total
                if (pos == limit) {
                    pos = 0
                    limit = 0
                }
                return HostCommand(kind, payload)
            }
        }
    }
}

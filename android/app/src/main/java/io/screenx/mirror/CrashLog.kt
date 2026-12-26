package io.screenx.mirror

import android.content.Context
import android.os.Build
import android.util.Log
import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

/**
 * Minimal on-device crash & lifecycle logger (never invoked on steady-state video/audio frames).
 */
object CrashLog {
    private const val TAG = "ScreenXAOA"
    private const val LOG_FILE = "screenx_debug.log"
    private const val PREFS_NAME = "screenx_diag"
    private const val KEY_STATUS = "last_status"
    private const val MAX_LOG_BYTES = 48 * 1024L

    private val lock = Any()
    @Volatile
    private var handlerInstalled = false
    @Volatile
    private var statusListener: (() -> Unit)? = null

    fun setStatusListener(cb: (() -> Unit)?) {
        statusListener = cb
    }

    fun installUncaughtHandler(context: Context) {
        if (handlerInstalled) return
        val appCtx = context.applicationContext
        val previous = Thread.getDefaultUncaughtExceptionHandler()
        Thread.setDefaultUncaughtExceptionHandler { thread, throwable ->
            record(
                appCtx,
                "CRASH",
                "Uncaught exception on '${thread.name}' (Android ${Build.VERSION.RELEASE}, SDK ${Build.VERSION.SDK_INT}, ${Build.MANUFACTURER} ${Build.MODEL})",
                throwable
            )
            setStatus(appCtx, "Crash: ${throwable.javaClass.simpleName}: ${throwable.message ?: "no message"}")
            previous?.uncaughtException(thread, throwable)
        }
        handlerInstalled = true
    }

    fun record(context: Context, level: String, message: String, error: Throwable? = null) {
        val ts = SimpleDateFormat("HH:mm:ss.SSS", Locale.US).format(Date())
        val line = buildString {
            append("[$ts][$level] ").append(message)
            if (error != null) {
                append('\n').append(Log.getStackTraceString(error).trimEnd())
            }
            append('\n')
        }
        if (error != null) {
            Log.e(TAG, message, error)
        } else {
            Log.i(TAG, message)
        }
        synchronized(lock) {
            runCatching {
                val file = File(context.applicationContext.filesDir, LOG_FILE)
                if (file.exists() && file.length() > MAX_LOG_BYTES) {
                    val tail = file.readText(Charsets.UTF_8).takeLast((MAX_LOG_BYTES / 2).toInt())
                    file.writeText("--- truncated ---\n$tail", Charsets.UTF_8)
                }
                file.appendText(line, Charsets.UTF_8)
            }
        }
    }

    fun setStatus(context: Context, status: String) {
        runCatching {
            context.applicationContext
                .getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
                .edit()
                .putString(KEY_STATUS, status)
                .apply()
        }
        statusListener?.invoke()
    }

    fun getStatus(context: Context): String {
        return runCatching {
            context.applicationContext
                .getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
                .getString(KEY_STATUS, null)
        }.getOrNull() ?: "Colokkan kabel USB ke PC (ScreenX)"
    }

    fun readLog(context: Context): String {
        synchronized(lock) {
            return runCatching {
                val file = File(context.applicationContext.filesDir, LOG_FILE)
                if (!file.exists()) "(belum ada log)" else file.readText(Charsets.UTF_8)
            }.getOrElse { "Gagal membaca log: ${it.message}" }
        }
    }

    fun clear(context: Context) {
        synchronized(lock) {
            runCatching {
                val file = File(context.applicationContext.filesDir, LOG_FILE)
                if (file.exists()) file.delete()
            }
        }
    }
}

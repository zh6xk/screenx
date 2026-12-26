package io.screenx.mirror

import android.Manifest
import android.app.Activity
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.graphics.Color
import android.graphics.Typeface
import android.hardware.usb.UsbAccessory
import android.hardware.usb.UsbManager
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import android.util.DisplayMetrics
import android.view.Gravity
import android.widget.Button
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.Switch
import android.widget.TextView
import android.widget.Toast
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat

class MainActivity : AppCompatActivity() {
    companion object {
        private const val ACTION_USB_PERMISSION = "io.screenx.mirror.USB_PERMISSION"
    }

    private lateinit var statusView: TextView
    private lateinit var logView: TextView
    private lateinit var hevcSwitch: Switch
    private lateinit var audioSwitch: Switch
    private var receiverRegistered = false
    private var askedNotifPermission = false

    private val captureLauncher = registerForActivityResult(
        ActivityResultContracts.StartActivityForResult()
    ) { result ->
        val data = result.data
        if (result.resultCode == Activity.RESULT_OK && data != null) {
            startMirrorService(result.resultCode, data)
        } else {
            val msg = "Screen capture permission denied or canceled"
            CrashLog.record(this, "WARN", msg)
            CrashLog.setStatus(this, msg)
            refreshDiagUi()
        }
    }

    private val notifPermLauncher = registerForActivityResult(
        ActivityResultContracts.RequestPermission()
    ) { granted ->
        CrashLog.record(this, "INFO", "POST_NOTIFICATIONS granted=$granted")
    }

    private val audioPermLauncher = registerForActivityResult(
        ActivityResultContracts.RequestPermission()
    ) { granted ->
        CrashLog.record(this, "INFO", "RECORD_AUDIO granted=$granted")
        audioSwitch.isChecked = granted
        refreshDiagUi()
    }

    private val usbPermissionReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            if (intent.action != ACTION_USB_PERMISSION) return
            val acc: UsbAccessory? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                intent.getParcelableExtra(UsbManager.EXTRA_ACCESSORY, UsbAccessory::class.java)
            } else {
                @Suppress("DEPRECATION")
                intent.getParcelableExtra(UsbManager.EXTRA_ACCESSORY)
            }
            val granted = intent.getBooleanExtra(UsbManager.EXTRA_PERMISSION_GRANTED, false)
            CrashLog.record(
                this@MainActivity,
                "INFO",
                "USB permission result: granted=$granted, accessory=${acc?.model ?: "null"}"
            )
            if (granted && acc != null) {
                launchScreenCapturePrompt()
            } else {
                CrashLog.setStatus(this@MainActivity, "USB Accessory permission denied")
                refreshDiagUi()
            }
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        CrashLog.installUncaughtHandler(this)
        CrashLog.record(
            this,
            "INFO",
            "MainActivity onCreate (Android ${Build.VERSION.RELEASE}, SDK ${Build.VERSION.SDK_INT}, ${Build.MANUFACTURER} ${Build.MODEL})"
        )

        val scroll = ScrollView(this).apply {
            setBackgroundColor(Color.parseColor("#0B1120"))
            isFillViewport = true
        }
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER_HORIZONTAL
            setPadding(48, 64, 48, 48)
        }
        val title = TextView(this).apply {
            text = "ScreenX USB Mirror"
            textSize = 24f
            setTextColor(Color.parseColor("#F1F5F9"))
            gravity = Gravity.CENTER
        }
        statusView = TextView(this).apply {
            text = CrashLog.getStatus(this@MainActivity)
            textSize = 14f
            setTextColor(Color.parseColor("#94A3B8"))
            gravity = Gravity.CENTER
            setPadding(0, 16, 0, 28)
        }
        hevcSwitch = Switch(this).apply {
            text = "Use HEVC (H.265)"
            setTextColor(Color.parseColor("#E2E8F0"))
            setPadding(0, 0, 0, 16)
        }
        audioSwitch = Switch(this).apply {
            text = "Capture internal audio"
            isChecked = ContextCompat.checkSelfPermission(
                this@MainActivity,
                Manifest.permission.RECORD_AUDIO
            ) == PackageManager.PERMISSION_GRANTED
            setTextColor(Color.parseColor("#E2E8F0"))
            setPadding(0, 0, 0, 28)
            setOnCheckedChangeListener { _, checked ->
                if (checked && ContextCompat.checkSelfPermission(
                        this@MainActivity,
                        Manifest.permission.RECORD_AUDIO
                    ) != PackageManager.PERMISSION_GRANTED
                ) {
                    audioPermLauncher.launch(Manifest.permission.RECORD_AUDIO)
                }
            }
        }
        val startBtn = Button(this).apply {
            text = "Start Mirroring"
            setBackgroundColor(Color.parseColor("#2563EB"))
            setTextColor(Color.WHITE)
            setOnClickListener { requestProjection() }
        }
        val stopBtn = Button(this).apply {
            text = "Stop"
            setBackgroundColor(Color.parseColor("#1E293B"))
            setTextColor(Color.parseColor("#F8FAFC"))
            setOnClickListener {
                runCatching {
                    startService(Intent(this@MainActivity, MirrorService::class.java).apply {
                        action = MirrorService.ACTION_STOP
                    })
                }
                CrashLog.setStatus(this@MainActivity, "Stopped")
                refreshDiagUi()
            }
        }

        val logHeader = TextView(this).apply {
            text = "Diagnostic / Crash Log"
            textSize = 13f
            setTextColor(Color.parseColor("#CBD5E1"))
            setPadding(0, 36, 0, 8)
        }
        val logScroll = ScrollView(this).apply {
            setBackgroundColor(Color.parseColor("#0F172A"))
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                520
            )
            setPadding(20, 16, 20, 16)
        }
        logView = TextView(this).apply {
            text = CrashLog.readLog(this@MainActivity)
            textSize = 11f
            typeface = Typeface.MONOSPACE
            setTextColor(Color.parseColor("#93C5FD"))
            setTextIsSelectable(true)
        }
        logScroll.addView(logView)

        val logBtns = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER
            setPadding(0, 16, 0, 0)
        }
        val copyBtn = Button(this).apply {
            text = "Copy Log"
            setBackgroundColor(Color.parseColor("#1E293B"))
            setTextColor(Color.parseColor("#E2E8F0"))
            setOnClickListener {
                val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                cm.setPrimaryClip(ClipData.newPlainText("ScreenX Log", CrashLog.readLog(this@MainActivity)))
                Toast.makeText(this@MainActivity, "Log copied", Toast.LENGTH_SHORT).show()
            }
        }
        val clearBtn = Button(this).apply {
            text = "Clear Log"
            setBackgroundColor(Color.parseColor("#1E293B"))
            setTextColor(Color.parseColor("#CBD5E1"))
            setOnClickListener {
                CrashLog.clear(this@MainActivity)
                refreshDiagUi()
            }
        }
        logBtns.addView(copyBtn)
        logBtns.addView(clearBtn)

        root.addView(title)
        root.addView(statusView)
        root.addView(hevcSwitch)
        root.addView(audioSwitch)
        root.addView(startBtn)
        root.addView(stopBtn)
        root.addView(logHeader)
        root.addView(logScroll)
        root.addView(logBtns)
        scroll.addView(root)
        setContentView(scroll)

        registerUsbReceiver()
        CrashLog.setListener { runOnUiThread { refreshDiagUi() } }
        maybeAskNotificationPermission()
        handleIncomingIntent(intent)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleIncomingIntent(intent)
    }

    override fun onResume() {
        super.onResume()
        refreshDiagUi()
    }

    override fun onDestroy() {
        CrashLog.setListener(null)
        if (receiverRegistered) {
            runCatching { unregisterReceiver(usbPermissionReceiver) }
            receiverRegistered = false
        }
        super.onDestroy()
    }

    private fun registerUsbReceiver() {
        if (receiverRegistered) return
        val filter = IntentFilter(ACTION_USB_PERMISSION)
        ContextCompat.registerReceiver(
            this,
            usbPermissionReceiver,
            filter,
            ContextCompat.RECEIVER_NOT_EXPORTED
        )
        receiverRegistered = true
    }

    private fun maybeAskNotificationPermission() {
        if (askedNotifPermission || Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return
        askedNotifPermission = true
        if (ContextCompat.checkSelfPermission(
                this,
                Manifest.permission.POST_NOTIFICATIONS
            ) != PackageManager.PERMISSION_GRANTED
        ) {
            notifPermLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
        }
    }

    private fun handleIncomingIntent(intent: Intent?) {
        if (intent?.action == UsbManager.ACTION_USB_ACCESSORY_ATTACHED) {
            CrashLog.record(this, "INFO", "USB_ACCESSORY_ATTACHED intent received")
            CrashLog.setStatus(this, "USB Accessory connected — grant screen capture to start")
            refreshDiagUi()
            requestProjection()
        }
    }

    private fun findScreenXAccessory(usb: UsbManager): UsbAccessory? {
        return runCatching {
            usb.accessoryList?.firstOrNull {
                it.manufacturer == "ScreenX" && it.model == "ScreenX Mirror"
            }
        }.onFailure {
            CrashLog.record(this, "ERROR", "Failed reading usb.accessoryList", it)
        }.getOrNull()
    }

    private fun requestProjection() {
        val usb = getSystemService(Context.USB_SERVICE) as UsbManager
        val acc = findScreenXAccessory(usb)
        if (acc == null) {
            val msg = "ScreenX PC accessory not detected yet"
            CrashLog.record(this, "WARN", msg)
            CrashLog.setStatus(this, msg)
            refreshDiagUi()
            return
        }

        if (!usb.hasPermission(acc)) {
            CrashLog.record(this, "INFO", "Requesting USB Accessory permission for ${acc.model}")
            CrashLog.setStatus(this, "Allow USB Accessory permission...")
            refreshDiagUi()
            // Explicit package intent + FLAG_MUTABLE satisfies Android 14/15 PendingIntent rules.
            val permIntent = Intent(ACTION_USB_PERMISSION).setPackage(packageName)
            val flags = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_MUTABLE
            } else {
                PendingIntent.FLAG_UPDATE_CURRENT
            }
            val pi = PendingIntent.getBroadcast(this, 0, permIntent, flags)
            runCatching { usb.requestPermission(acc, pi) }.onFailure {
                CrashLog.record(this, "ERROR", "usb.requestPermission() failed", it)
                CrashLog.setStatus(this, "USB permission request failed: ${it.message}")
                refreshDiagUi()
            }
            return
        }

        launchScreenCapturePrompt()
    }

    private fun launchScreenCapturePrompt() {
        try {
            val mpm = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
            captureLauncher.launch(mpm.createScreenCaptureIntent())
        } catch (t: Throwable) {
            CrashLog.record(this, "ERROR", "Failed to launch screen capture prompt", t)
            CrashLog.setStatus(this, "Screen capture prompt error: ${t.message}")
            refreshDiagUi()
        }
    }

    private fun readDisplayMetrics(): Triple<Int, Int, Int> {
        val dpi = resources.configuration.densityDpi.coerceAtLeast(120)
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val bounds = windowManager.maximumWindowMetrics.bounds
            Triple(bounds.width(), bounds.height(), dpi)
        } else {
            val metrics = DisplayMetrics()
            @Suppress("DEPRECATION")
            windowManager.defaultDisplay.getRealMetrics(metrics)
            Triple(metrics.widthPixels, metrics.heightPixels, metrics.densityDpi.coerceAtLeast(120))
        }
    }

    private fun startMirrorService(resultCode: Int, data: Intent) {
        val (w, h, dpi) = readDisplayMetrics()
        val wantsAudio = audioSwitch.isChecked && ContextCompat.checkSelfPermission(
            this,
            Manifest.permission.RECORD_AUDIO
        ) == PackageManager.PERMISSION_GRANTED
        val svc = Intent(this, MirrorService::class.java).apply {
            action = MirrorService.ACTION_START
            putExtra(MirrorService.EXTRA_RESULT_CODE, resultCode)
            putExtra(MirrorService.EXTRA_DATA, data)
            putExtra(MirrorService.EXTRA_USE_HEVC, hevcSwitch.isChecked)
            putExtra(MirrorService.EXTRA_CAPTURE_AUDIO, wantsAudio)
            putExtra(MirrorService.EXTRA_BITRATE_MBPS, 20)
            putExtra(MirrorService.EXTRA_WIDTH, w)
            putExtra(MirrorService.EXTRA_HEIGHT, h)
            putExtra(MirrorService.EXTRA_DPI, dpi)
        }
        try {
            CrashLog.record(this, "INFO", "Starting MirrorService (${w}x${h}@${dpi}dpi, hevc=${hevcSwitch.isChecked}, audio=$wantsAudio)")
            CrashLog.setStatus(this, "Starting USB mirror service...")
            ContextCompat.startForegroundService(this, svc)
        } catch (t: Throwable) {
            CrashLog.record(this, "ERROR", "startForegroundService failed", t)
            CrashLog.setStatus(this, "Service start failed: ${t.javaClass.simpleName}: ${t.message}")
        }
        refreshDiagUi()
    }

    private fun refreshDiagUi() {
        statusView.text = CrashLog.getStatus(this)
        logView.text = CrashLog.readLog(this)
    }
}

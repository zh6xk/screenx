package io.screenx.mirror

import android.Manifest
import android.app.Activity
import android.app.AlertDialog
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.hardware.usb.UsbAccessory
import android.hardware.usb.UsbManager
import android.media.projection.MediaProjectionManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.text.TextUtils
import android.util.DisplayMetrics
import android.view.Gravity
import android.view.View
import android.view.WindowInsets
import android.widget.Button
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Lightweight, zero-AndroidX Plug & Play launcher for ScreenX AOA 2.0 USB mirroring.
 * Automatically runs permissions -> USB permission -> screen capture as soon as the USB cable
 * attaches, keeping UI layout and memory overhead negligible.
 */
class MainActivity : Activity() {
    companion object {
        private const val ACTION_USB_PERMISSION = "io.screenx.mirror.USB_PERMISSION"
        private const val REQ_RUNTIME_PERMS = 1001
        private const val REQ_SCREEN_CAPTURE = 1002
    }

    private lateinit var rootFrame: FrameLayout
    private lateinit var updateBanner: TextView
    private lateinit var statusView: TextView
    private lateinit var dimensView: TextView
    private lateinit var actionBtn: Button
    private lateinit var checkUpdateBtn: Button

    private var receiverRegistered = false
    private var flowInFlight = false
    private var askedRuntimePerms = false
    private var availableUpdate: UpdateChecker.UpdateInfo? = null
    private val updateCheckInFlight = AtomicBoolean(false)

    private val usbReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            when (intent.action) {
                ACTION_USB_PERMISSION -> {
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
                        flowInFlight = false
                        CrashLog.setStatus(this@MainActivity, "Izin USB ditolak — ketuk layar untuk coba lagi")
                        refreshUi()
                    }
                }
                UsbManager.ACTION_USB_ACCESSORY_DETACHED -> {
                    flowInFlight = false
                    askedRuntimePerms = false
                    CrashLog.setStatus(this@MainActivity, "Colokkan kabel USB ke PC (ScreenX)")
                    refreshUi()
                }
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

        buildMinimalUi()
        registerUsbReceiver()
        CrashLog.setStatusListener { runOnUiThread { refreshUi() } }
        updateDimensionsLabel()
        refreshUi()
        checkForUpdatesAsync()

        if (!handleIncomingIntent(intent)) {
            maybeAutoStartIfAttached()
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        if (!handleIncomingIntent(intent)) {
            maybeAutoStartIfAttached()
        }
    }

    override fun onResume() {
        super.onResume()
        updateDimensionsLabel()
        refreshUi()
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        updateDimensionsLabel()
    }

    override fun onDestroy() {
        CrashLog.setStatusListener(null)
        if (receiverRegistered) {
            runCatching { unregisterReceiver(usbReceiver) }
            receiverRegistered = false
        }
        super.onDestroy()
    }

    private fun dp(value: Int): Int = (value * resources.displayMetrics.density).toInt()

    private fun makePillBg(colorHex: String): GradientDrawable {
        return GradientDrawable().apply {
            shape = GradientDrawable.RECTANGLE
            cornerRadius = dp(24).toFloat()
            setColor(Color.parseColor(colorHex))
        }
    }

    private fun makeBannerBg(): GradientDrawable {
        return GradientDrawable().apply {
            shape = GradientDrawable.RECTANGLE
            cornerRadius = dp(14).toFloat()
            setColor(Color.parseColor("#112238"))
            setStroke(dp(1).coerceAtLeast(1), Color.parseColor("#38BDF8"))
        }
    }

    private fun buildMinimalUi() {
        rootFrame = FrameLayout(this).apply {
            setBackgroundColor(Color.parseColor("#0B0F17"))
            setPadding(dp(24), dp(24), dp(24), dp(24))
        }

        // Respect system gesture/status bar insets on Android 15/16 edge-to-edge.
        rootFrame.setOnApplyWindowInsetsListener { v, insets ->
            val padH = dp(24)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                val bars = insets.getInsets(WindowInsets.Type.systemBars())
                v.setPadding(padH + bars.left, dp(24) + bars.top, padH + bars.right, dp(16) + bars.bottom)
            } else {
                @Suppress("DEPRECATION")
                v.setPadding(
                    padH + insets.systemWindowInsetLeft,
                    dp(24) + insets.systemWindowInsetTop,
                    padH + insets.systemWindowInsetRight,
                    dp(16) + insets.systemWindowInsetBottom
                )
            }
            insets
        }

        val shell = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
        }

        // Manual notification-only update banner (shown only when a newer Android APK release exists).
        updateBanner = TextView(this).apply {
            visibility = View.GONE
            textSize = 12f
            setTextColor(Color.parseColor("#E0F2FE"))
            gravity = Gravity.CENTER
            maxLines = 1
            ellipsize = TextUtils.TruncateAt.END
            background = makeBannerBg()
            setPadding(dp(14), dp(8), dp(14), dp(8))
            isClickable = true
            isFocusable = true
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.WRAP_CONTENT,
                LinearLayout.LayoutParams.WRAP_CONTENT
            ).apply {
                gravity = Gravity.CENTER_HORIZONTAL
                bottomMargin = dp(8)
            }
            setOnClickListener {
                openReleasesPage(availableUpdate?.releaseUrl ?: UpdateChecker.RELEASES_PAGE_URL)
            }
        }

        val center = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                0,
                1f
            )
            setOnClickListener {
                if (!MirrorService.isRunning.get() && !flowInFlight) {
                    runPlugAndPlayFlow(forceReaskPerms = false)
                }
            }
        }

        val title = TextView(this).apply {
            text = "ScreenX"
            textSize = 34f
            typeface = Typeface.create(Typeface.DEFAULT, Typeface.BOLD)
            setTextColor(Color.parseColor("#F8FAFC"))
            gravity = Gravity.CENTER
        }
        val subtitle = TextView(this).apply {
            text = "Plug & Play USB Mirror"
            textSize = 15f
            setTextColor(Color.parseColor("#94A3B8"))
            gravity = Gravity.CENTER
            setPadding(0, dp(6), 0, 0)
        }
        val urlHint = TextView(this).apply {
            text = "https://github.com/zh6xk/screenx"
            textSize = 13f
            setTextColor(Color.parseColor("#38BDF8"))
            gravity = Gravity.CENTER
            setPadding(0, dp(6), 0, 0)
        }
        statusView = TextView(this).apply {
            textSize = 13f
            setTextColor(Color.parseColor("#CBD5E1"))
            gravity = Gravity.CENTER
            setPadding(dp(12), dp(28), dp(12), dp(18))
        }
        actionBtn = Button(this).apply {
            textSize = 13f
            isAllCaps = false
            setTextColor(Color.WHITE)
            setPadding(dp(28), dp(10), dp(28), dp(10))
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.WRAP_CONTENT,
                LinearLayout.LayoutParams.WRAP_CONTENT
            )
            setOnClickListener {
                if (MirrorService.isRunning.get()) {
                    runCatching {
                        startService(Intent(this@MainActivity, MirrorService::class.java).apply {
                            action = MirrorService.ACTION_STOP
                        })
                    }
                    CrashLog.setStatus(this@MainActivity, "Berhenti — ketuk Mulai untuk lanjut")
                    refreshUi()
                } else if (!flowInFlight) {
                    runPlugAndPlayFlow(forceReaskPerms = false)
                }
            }
        }

        center.addView(title)
        center.addView(subtitle)
        center.addView(urlHint)
        center.addView(statusView)
        center.addView(actionBtn)

        val bottomBar = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER_HORIZONTAL
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                LinearLayout.LayoutParams.WRAP_CONTENT
            )
        }
        dimensView = TextView(this).apply {
            textSize = 12f
            typeface = Typeface.MONOSPACE
            setTextColor(Color.parseColor("#64748B"))
            gravity = Gravity.CENTER
            setPadding(0, 0, 0, dp(8))
        }
        val linksRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER
        }
        checkUpdateBtn = Button(this).apply {
            text = "Cek Update"
            textSize = 12f
            isAllCaps = false
            minHeight = 0
            minimumHeight = 0
            minWidth = 0
            minimumWidth = 0
            stateListAnimator = null
            setTextColor(Color.parseColor("#38BDF8"))
            background = makePillBg("#111C2D")
            setPadding(dp(12), dp(5), dp(12), dp(5))
            setOnClickListener {
                openReleasesPage(availableUpdate?.releaseUrl ?: UpdateChecker.RELEASES_PAGE_URL)
            }
        }
        val sep = TextView(this).apply {
            text = "·"
            textSize = 12f
            setTextColor(Color.parseColor("#334155"))
            setPadding(dp(10), 0, dp(10), 0)
        }
        val logLink = TextView(this).apply {
            text = "Log"
            textSize = 12f
            setTextColor(Color.parseColor("#475569"))
            setPadding(dp(6), dp(5), dp(6), dp(5))
            isClickable = true
            isFocusable = true
            setOnClickListener { showLogDialog() }
        }
        linksRow.addView(checkUpdateBtn)
        linksRow.addView(sep)
        linksRow.addView(logLink)

        bottomBar.addView(dimensView)
        bottomBar.addView(linksRow)

        shell.addView(updateBanner)
        shell.addView(center)
        shell.addView(bottomBar)
        rootFrame.addView(shell)
        setContentView(rootFrame)
    }

    private fun checkForUpdatesAsync() {
        if (!updateCheckInFlight.compareAndSet(false, true)) return
        val currentVersion = UpdateChecker.getCurrentVersionName(this)
        Thread({
            try {
                when (val result = UpdateChecker.checkLatest(currentVersion)) {
                    is UpdateChecker.CheckResult.Available -> {
                        CrashLog.record(
                            this,
                            "INFO",
                            "Update available: v${result.info.version} (current v$currentVersion)"
                        )
                        runOnUiThread {
                            if (isFinishing || isDestroyed) return@runOnUiThread
                            availableUpdate = result.info
                            updateBanner.text = "Update v${result.info.version} tersedia · Ketuk untuk buka rilis"
                            updateBanner.visibility = View.VISIBLE
                        }
                    }
                    is UpdateChecker.CheckResult.UpToDate -> {
                        CrashLog.record(this, "INFO", "App up to date (v${result.currentVersion})")
                    }
                    is UpdateChecker.CheckResult.Error -> {
                        CrashLog.record(this, "INFO", "Update check skipped: ${result.message}")
                    }
                }
            } finally {
                updateCheckInFlight.set(false)
            }
        }, "screenx-update-check").apply {
            isDaemon = true
            start()
        }
    }

    private fun openReleasesPage(url: String) {
        val safeUrl = if (url.startsWith("https://")) url else UpdateChecker.RELEASES_PAGE_URL
        val browserIntent = Intent(Intent.ACTION_VIEW, Uri.parse(safeUrl)).apply {
            addCategory(Intent.CATEGORY_BROWSABLE)
        }
        runCatching { startActivity(browserIntent) }.onFailure {
            CrashLog.record(this, "WARN", "Failed opening browser URL: $safeUrl", it)
            Toast.makeText(this, "Tidak ada browser tersedia", Toast.LENGTH_SHORT).show()
        }
    }

    private fun showLogDialog() {
        val logText = TextView(this).apply {
            text = CrashLog.readLog(this@MainActivity)
            textSize = 11f
            typeface = Typeface.MONOSPACE
            setTextColor(Color.parseColor("#93C5FD"))
            setTextIsSelectable(true)
            setPadding(dp(16), dp(12), dp(16), dp(12))
        }
        val scroll = ScrollView(this).apply {
            addView(logText)
        }
        AlertDialog.Builder(this)
            .setTitle("ScreenX Log")
            .setView(scroll)
            .setPositiveButton("Salin") { _, _ ->
                val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                cm.setPrimaryClip(ClipData.newPlainText("ScreenX Log", CrashLog.readLog(this)))
                Toast.makeText(this, "Log disalin", Toast.LENGTH_SHORT).show()
            }
            .setNeutralButton("Hapus") { _, _ ->
                CrashLog.clear(this)
                Toast.makeText(this, "Log dihapus", Toast.LENGTH_SHORT).show()
            }
            .setNegativeButton("Tutup", null)
            .show()
    }

    private fun registerUsbReceiver() {
        if (receiverRegistered) return
        val filter = IntentFilter().apply {
            addAction(ACTION_USB_PERMISSION)
            addAction(UsbManager.ACTION_USB_ACCESSORY_DETACHED)
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            registerReceiver(usbReceiver, filter, Context.RECEIVER_NOT_EXPORTED)
        } else {
            @Suppress("UnspecifiedRegisterReceiverFlag")
            registerReceiver(usbReceiver, filter)
        }
        receiverRegistered = true
    }

    private fun handleIncomingIntent(intent: Intent?): Boolean {
        if (intent?.action == UsbManager.ACTION_USB_ACCESSORY_ATTACHED) {
            CrashLog.record(this, "INFO", "USB_ACCESSORY_ATTACHED received")
            if (!MirrorService.isRunning.get() && !flowInFlight) {
                runPlugAndPlayFlow(forceReaskPerms = false)
            }
            return true
        }
        return false
    }

    private fun maybeAutoStartIfAttached() {
        if (MirrorService.isRunning.get() || flowInFlight) return
        val usb = getSystemService(Context.USB_SERVICE) as UsbManager
        if (findScreenXAccessory(usb) != null) {
            runPlugAndPlayFlow(forceReaskPerms = false)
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

    private fun hasRecordAudioPermission(): Boolean {
        return checkSelfPermission(Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED
    }

    private fun runPlugAndPlayFlow(forceReaskPerms: Boolean) {
        if (MirrorService.isRunning.get() || flowInFlight) {
            refreshUi()
            return
        }
        val usb = getSystemService(Context.USB_SERVICE) as UsbManager
        if (findScreenXAccessory(usb) == null) {
            CrashLog.setStatus(this, "Colokkan kabel USB ke PC (ScreenX)")
            refreshUi()
            return
        }

        flowInFlight = true
        if (forceReaskPerms) askedRuntimePerms = false

        val missingPerms = mutableListOf<String>()
        if (!askedRuntimePerms) {
            if (!hasRecordAudioPermission()) {
                missingPerms.add(Manifest.permission.RECORD_AUDIO)
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
                checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
            ) {
                missingPerms.add(Manifest.permission.POST_NOTIFICATIONS)
            }
        }

        if (missingPerms.isNotEmpty()) {
            askedRuntimePerms = true
            CrashLog.setStatus(this, "Meminta izin audio & notifikasi...")
            refreshUi()
            requestPermissions(missingPerms.toTypedArray(), REQ_RUNTIME_PERMS)
            return
        }

        continueAfterRuntimePermissions()
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode != REQ_RUNTIME_PERMS) return
        for (i in permissions.indices) {
            val ok = grantResults.getOrNull(i) == PackageManager.PERMISSION_GRANTED
            CrashLog.record(this, "INFO", "${permissions[i]} granted=$ok")
        }
        continueAfterRuntimePermissions()
    }

    private fun continueAfterRuntimePermissions() {
        val usb = getSystemService(Context.USB_SERVICE) as UsbManager
        val acc = findScreenXAccessory(usb)
        if (acc == null) {
            flowInFlight = false
            CrashLog.setStatus(this, "Kabel USB terputus")
            refreshUi()
            return
        }

        if (!usb.hasPermission(acc)) {
            CrashLog.record(this, "INFO", "Requesting USB Accessory permission for ${acc.model}")
            CrashLog.setStatus(this, "Izinkan akses aksesori USB...")
            refreshUi()
            val permIntent = Intent(ACTION_USB_PERMISSION).setPackage(packageName)
            val flags = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_MUTABLE
            } else {
                PendingIntent.FLAG_UPDATE_CURRENT
            }
            val pi = PendingIntent.getBroadcast(this, 0, permIntent, flags)
            runCatching { usb.requestPermission(acc, pi) }.onFailure {
                flowInFlight = false
                CrashLog.record(this, "ERROR", "usb.requestPermission() failed", it)
                CrashLog.setStatus(this, "Gagal meminta izin USB: ${it.message}")
                refreshUi()
            }
            return
        }

        launchScreenCapturePrompt()
    }

    private fun launchScreenCapturePrompt() {
        try {
            CrashLog.setStatus(this, "Izinkan perekaman layar untuk mulai...")
            refreshUi()
            val mpm = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
            @Suppress("DEPRECATION")
            startActivityForResult(mpm.createScreenCaptureIntent(), REQ_SCREEN_CAPTURE)
        } catch (t: Throwable) {
            flowInFlight = false
            CrashLog.record(this, "ERROR", "Failed to launch screen capture prompt", t)
            CrashLog.setStatus(this, "Gagal membuka dialog rekam layar: ${t.message}")
            refreshUi()
        }
    }

    @Deprecated("Deprecated in Java")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        @Suppress("DEPRECATION")
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != REQ_SCREEN_CAPTURE) return
        flowInFlight = false
        if (resultCode == Activity.RESULT_OK && data != null) {
            startMirrorService(resultCode, data)
        } else {
            CrashLog.record(this, "WARN", "Screen capture prompt canceled")
            CrashLog.setStatus(this, "Dibatalkan — ketuk layar untuk mulai ulang")
            refreshUi()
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

    private fun updateDimensionsLabel() {
        val (w, h, _) = readDisplayMetrics()
        dimensView.text = "width = $w  height = $h"
    }

    private fun startMirrorService(resultCode: Int, data: Intent) {
        val (w, h, dpi) = readDisplayMetrics()
        val wantsAudio = hasRecordAudioPermission()
        val svc = Intent(this, MirrorService::class.java).apply {
            action = MirrorService.ACTION_START
            putExtra(MirrorService.EXTRA_RESULT_CODE, resultCode)
            putExtra(MirrorService.EXTRA_DATA, data)
            putExtra(MirrorService.EXTRA_USE_HEVC, false)
            putExtra(MirrorService.EXTRA_CAPTURE_AUDIO, wantsAudio)
            putExtra(MirrorService.EXTRA_BITRATE_MBPS, 20)
            putExtra(MirrorService.EXTRA_WIDTH, w)
            putExtra(MirrorService.EXTRA_HEIGHT, h)
            putExtra(MirrorService.EXTRA_DPI, dpi)
        }
        try {
            CrashLog.record(this, "INFO", "Starting MirrorService (${w}x${h}@${dpi}dpi, audio=$wantsAudio)")
            CrashLog.setStatus(this, "Menjalankan USB mirror...")
            startForegroundService(svc)
        } catch (t: Throwable) {
            CrashLog.record(this, "ERROR", "startForegroundService failed", t)
            CrashLog.setStatus(this, "Gagal menjalankan service: ${t.javaClass.simpleName}: ${t.message}")
        }
        refreshUi()
    }

    private fun refreshUi() {
        val active = MirrorService.isRunning.get()
        statusView.text = CrashLog.getStatus(this)
        val hasUsb = runCatching {
            findScreenXAccessory(getSystemService(Context.USB_SERVICE) as UsbManager) != null
        }.getOrDefault(false)

        when {
            active -> {
                actionBtn.visibility = View.VISIBLE
                actionBtn.text = "Stop"
                actionBtn.background = makePillBg("#DC2626")
            }
            flowInFlight -> {
                actionBtn.visibility = View.GONE
            }
            hasUsb -> {
                actionBtn.visibility = View.VISIBLE
                actionBtn.text = "Mulai"
                actionBtn.background = makePillBg("#2563EB")
            }
            else -> {
                actionBtn.visibility = View.GONE
            }
        }
    }
}

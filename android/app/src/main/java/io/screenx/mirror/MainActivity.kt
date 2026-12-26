package io.screenx.mirror

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.graphics.Color
import android.hardware.usb.UsbManager
import android.media.projection.MediaProjectionManager
import android.os.Bundle
import android.view.Gravity
import android.widget.Button
import android.widget.LinearLayout
import android.widget.Switch
import android.widget.TextView
import androidx.appcompat.app.AppCompatActivity

class MainActivity : AppCompatActivity() {
    private val REQ_CAPTURE = 4001
    private lateinit var statusView: TextView
    private lateinit var hevcSwitch: Switch

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER
            setBackgroundColor(Color.parseColor("#0B1120"))
            setPadding(48, 48, 48, 48)
        }
        val title = TextView(this).apply {
            text = "ScreenX USB Mirror"
            textSize = 24f
            setTextColor(Color.parseColor("#F1F5F9"))
            gravity = Gravity.CENTER
        }
        statusView = TextView(this).apply {
            text = "Plug into PC running ScreenX (No USB Debugging needed)"
            textSize = 14f
            setTextColor(Color.parseColor("#94A3B8"))
            gravity = Gravity.CENTER
            setPadding(0, 16, 0, 32)
        }
        hevcSwitch = Switch(this).apply {
            text = "Use HEVC (H.265)"
            setTextColor(Color.parseColor("#E2E8F0"))
            setPadding(0, 0, 0, 32)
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
                startService(Intent(this@MainActivity, MirrorService::class.java).apply {
                    action = MirrorService.ACTION_STOP
                })
                statusView.text = "Stopped"
            }
        }

        root.addView(title)
        root.addView(statusView)
        root.addView(hevcSwitch)
        root.addView(startBtn)
        root.addView(stopBtn)
        setContentView(root)

        if (intent?.action == UsbManager.ACTION_USB_ACCESSORY_ATTACHED) {
            statusView.text = "USB Accessory connected — grant screen capture to start"
            requestProjection()
        }
    }

    private fun requestProjection() {
        val usb = getSystemService(Context.USB_SERVICE) as UsbManager
        val acc = usb.accessoryList?.firstOrNull {
            it.manufacturer == "ScreenX" && it.model == "ScreenX Mirror"
        }
        if (acc == null) {
            statusView.text = "ScreenX PC accessory not detected yet"
            return
        }
        val mpm = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
        @Suppress("DEPRECATION")
        startActivityForResult(mpm.createScreenCaptureIntent(), REQ_CAPTURE)
    }

    @Deprecated("Deprecated in Java")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        @Suppress("DEPRECATION")
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode == REQ_CAPTURE && resultCode == Activity.RESULT_OK && data != null) {
            val svc = Intent(this, MirrorService::class.java).apply {
                action = MirrorService.ACTION_START
                putExtra(MirrorService.EXTRA_RESULT_CODE, resultCode)
                putExtra(MirrorService.EXTRA_DATA, data)
                putExtra(MirrorService.EXTRA_USE_HEVC, hevcSwitch.isChecked)
                putExtra(MirrorService.EXTRA_BITRATE_MBPS, 20)
            }
            startForegroundService(svc)
            statusView.text = "Mirroring active over USB (AOA 2.0)"
        }
    }
}

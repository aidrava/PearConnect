package xyz.pearos.pearconnect

import android.Manifest
import android.animation.ValueAnimator
import android.app.Activity
import android.app.AlertDialog
import android.bluetooth.BluetoothManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.res.ColorStateList
import android.content.res.Configuration
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.RippleDrawable
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.provider.Settings
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.animation.LinearInterpolator
import android.widget.FrameLayout
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ProgressBar
import android.widget.ScrollView
import android.widget.TextView
import com.google.zxing.integration.android.IntentIntegrator
import java.util.concurrent.Executors

private enum class ChipState { ACTIVE, READY, OFF }

/** PearConnect home screen. Networking lives in CompanionEngine inside CompanionKeepAliveService. */
class MainActivity : Activity() {
    private val engine get() = CompanionKeepAliveService.engine(this)
    private val workers = Executors.newSingleThreadExecutor()
    private val handler = Handler(Looper.getMainLooper())

    private val dark by lazy {
        (resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK) == Configuration.UI_MODE_NIGHT_YES
    }
    private val cBg get() = if (dark) 0xff0b0f17.toInt() else 0xfff2f4f8.toInt()
    private val cCard get() = if (dark) 0xff161b26.toInt() else 0xffffffff.toInt()
    private val cText get() = if (dark) 0xffeef1f7.toInt() else 0xff0f1729.toInt()
    private val cSub get() = if (dark) 0xff8a93a6.toInt() else 0xff667085.toInt()
    private val cLine get() = if (dark) 0xff232a38.toInt() else 0xffe6e9f0.toInt()
    private val cAccent get() = if (dark) 0xff3d9bff.toInt() else 0xff0a84ff.toInt()
    private val cGreen = 0xff30d158.toInt()
    private val cOrange = 0xffff9f0a.toInt()

    private lateinit var heroCard: LinearLayout
    private lateinit var heroTitle: TextView
    private lateinit var heroSub: TextView
    private lateinit var pulse: PulseView
    private lateinit var wifiChip: Chip
    private lateinit var btChip: Chip
    private lateinit var pauseButton: ImageView
    private lateinit var tipsBox: LinearLayout
    private lateinit var desktopsBox: LinearLayout
    private lateinit var continuityBox: LinearLayout
    private lateinit var logView: TextView
    private lateinit var logBody: View
    private lateinit var logChevron: ImageView
    private val stats = HashMap<String, StatTile>()
    private val mediaSwitches = HashMap<String, android.widget.Switch>()
    private var syncingMedia = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val content = buildContent()
        setContentView(ScrollView(this).apply {
            isFillViewport = true
            setBackgroundColor(cBg)
            addView(content)
            // targetSdk 35 is edge-to-edge: keep content clear of the status and navigation bars.
            setOnApplyWindowInsetsListener { _, insets ->
                val (top, bottom) = if (Build.VERSION.SDK_INT >= 30)
                    insets.getInsets(android.view.WindowInsets.Type.systemBars()).let { it.top to it.bottom }
                else @Suppress("DEPRECATION") (insets.systemWindowInsetTop to insets.systemWindowInsetBottom)
                content.setPadding(dp(20), top + dp(14), dp(20), bottom + dp(24))
                insets
            }
        })
        engine.ui = this
        logView.text = synchronized(engine.logText) { engine.logText.toString().trim() }
        if (Build.VERSION.SDK_INT >= 33 &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED)
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 103)
        // Auto-connect: the foreground service keeps every transport listening/announcing.
        CompanionKeepAliveService.start(this)
        if (intent?.action == Intent.ACTION_SEND) engine.handleShareIntent(intent)
    }

    override fun onResume() {
        super.onResume()
        engine.ui = this
        if (PhoneActions.isRinging()) PhoneActions.stopRing(this)
        if (engine.isRunning) CompanionKeepAliveService.start(this)  // re-acquire camera/mic service types while visible
        refresh()
        handler.post(ticker)
    }

    override fun onPause() {
        handler.removeCallbacks(ticker)
        super.onPause()
    }

    private val ticker = object : Runnable {
        override fun run() {
            refresh()
            refreshPhoneHealth()
            handler.postDelayed(this, 15_000)
        }
    }

    // ------------------------------------------------------------------ layout

    private fun buildContent(): View {
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(18), dp(20), dp(28))
        }

        // Header: icon, title, pause toggle
        root.addView(LinearLayout(this).apply {
            gravity = Gravity.CENTER_VERTICAL
            addView(ImageView(context).apply {
                setImageResource(R.mipmap.ic_launcher)
                background = rounded(0, 13f)
                clipToOutline = true
            }, LinearLayout.LayoutParams(dp(44), dp(44)).apply { marginEnd = dp(12) })
            addView(LinearLayout(context).apply {
                orientation = LinearLayout.VERTICAL
                addView(text("PearConnect", 24f, cText, bold = true))
                addView(text("${Build.MANUFACTURER.replaceFirstChar { it.uppercase() }} ${Build.MODEL}", 13f, cSub))
            }, LinearLayout.LayoutParams(0, -2, 1f))
            pauseButton = ImageView(context).apply {
                setPadding(dp(10), dp(10), dp(10), dp(10))
                background = ripple(rounded(cCard, 22f, stroke = cLine), 22f)
                imageTintList = ColorStateList.valueOf(cText)
                setOnClickListener { togglePaused() }
            }
            addView(pauseButton, LinearLayout.LayoutParams(dp(44), dp(44)))
        }, params(bottom = 18))

        // Hero status card
        heroCard = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(20), dp(20), dp(18))
        }
        val heroTop = LinearLayout(this).apply { gravity = Gravity.CENTER_VERTICAL }
        val glyph = FrameLayout(this)
        pulse = PulseView(this)
        glyph.addView(pulse, FrameLayout.LayoutParams(-1, -1))
        glyph.addView(ImageView(this).apply {
            setImageResource(R.drawable.ic_laptop)
            imageTintList = ColorStateList.valueOf(0xffffffff.toInt())
        }, FrameLayout.LayoutParams(dp(30), dp(30), Gravity.CENTER))
        heroTop.addView(glyph, LinearLayout.LayoutParams(dp(72), dp(72)).apply { marginEnd = dp(14) })
        heroTop.addView(LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            heroTitle = text("", 20f, 0xffffffff.toInt(), bold = true)
            heroSub = text("", 14f, 0xddffffff.toInt()).apply { setPadding(0, dp(3), 0, 0) }
            addView(heroTitle); addView(heroSub)
        }, LinearLayout.LayoutParams(0, -2, 1f))
        heroCard.addView(heroTop)
        val chips = LinearLayout(this).apply { setPadding(0, dp(16), 0, 0) }
        wifiChip = Chip(R.drawable.ic_wifi)
        btChip = Chip(R.drawable.ic_bluetooth)
        chips.addView(wifiChip.view, LinearLayout.LayoutParams(0, -2, 1f).apply { marginEnd = dp(8) })
        chips.addView(btChip.view, LinearLayout.LayoutParams(0, -2, 1f))
        heroCard.addView(chips)
        root.addView(heroCard, params(bottom = 14))

        // Quick actions
        val actions = LinearLayout(this)
        actions.addView(actionTile(R.drawable.ic_send, "Send file") { pickFile() },
            LinearLayout.LayoutParams(0, -2, 1f).apply { marginEnd = dp(8) })
        actions.addView(actionTile(R.drawable.ic_clipboard, "Clipboard") { sendClipboard() },
            LinearLayout.LayoutParams(0, -2, 1f).apply { marginEnd = dp(8) })
        actions.addView(actionTile(R.drawable.ic_ping, "Ping") { engine.pingAll() },
            LinearLayout.LayoutParams(0, -2, 1f).apply { marginEnd = dp(8) })
        actions.addView(actionTile(R.drawable.ic_qr, "Scan QR") { scanPairQr() },
            LinearLayout.LayoutParams(0, -2, 1f))
        root.addView(actions, params(bottom = 14))

        // Setup tips (filled in refresh)
        tipsBox = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        root.addView(tipsBox, params(bottom = 0))

        // Continuity features
        root.addView(sectionLabel("Continuity"), params(bottom = 8, top = 6))
        continuityBox = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = rounded(cCard, 20f, stroke = cLine)
        }
        root.addView(continuityBox, params(bottom = 18))

        // Hotspot: the desktop joins with these when the phone's Wi-Fi hotspot comes on.
        root.addView(sectionLabel("Hotspot"), params(bottom = 8))
        val hotspotBox = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = rounded(cCard, 20f, stroke = cLine)
            setPadding(dp(16), dp(12), dp(16), dp(14))
        }
        hotspotBox.addView(text("Type them exactly as in your phone's hotspot settings so your desktop can join by itself.",
            13f, cSub).apply { setLineSpacing(0f, 1.1f) }, params(bottom = 6))
        hotspotBox.addView(prefField("Hotspot name", PhoneActions.PREF_HOTSPOT_SSID, password = false), params(top = 4))
        hotspotBox.addView(prefField("Hotspot password", PhoneActions.PREF_HOTSPOT_PSK, password = true), params(top = 4))
        root.addView(hotspotBox, params(bottom = 18))

        // Media: what this phone shares with the desktop.
        root.addView(sectionLabel("Media"), params(bottom = 8))
        val mediaBox = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = rounded(cCard, 20f, stroke = cLine)
        }
        listOf(
            Triple("camera", "Camera", "Use this phone as your desktop's webcam"),
            Triple("mic", "Microphone", "Use this phone as your desktop's microphone"),
            Triple("phone_audio", "Phone sound → computer", "Play what this phone plays through your desktop's speakers"),
        ).forEachIndexed { i, (key, title, sub) ->
            if (i > 0) mediaBox.addView(View(this).apply { setBackgroundColor(cLine) },
                LinearLayout.LayoutParams(-1, 1).apply { marginStart = dp(16) })
            val sw = android.widget.Switch(this).apply {
                setOnCheckedChangeListener { _, on ->
                    if (syncingMedia) return@setOnCheckedChangeListener
                    MediaPrefs.set(this@MainActivity, key, on)
                    engine.mediaPrefsChanged()
                }
            }
            mediaSwitches[key] = sw
            mediaBox.addView(LinearLayout(this).apply {
                gravity = Gravity.CENTER_VERTICAL
                setPadding(dp(16), dp(12), dp(14), dp(12))
                addView(LinearLayout(context).apply {
                    orientation = LinearLayout.VERTICAL
                    addView(text(title, 15f, cText, bold = true))
                    addView(text(sub, 13f, cSub))
                }, LinearLayout.LayoutParams(0, -2, 1f))
                addView(sw)
            })
        }
        root.addView(mediaBox, params(bottom = 18))

        // Sensors: Android's sensor-privacy switches, flipped through Quick Settings tiles.
        root.addView(sectionLabel("Sensors"), params(bottom = 8))
        val sensorBox = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = rounded(cCard, 20f, stroke = cLine)
        }
        val sensorPrefs = getSharedPreferences("identity", MODE_PRIVATE)
        listOf(
            Triple("sensors_off", "Sensors Off", "Turn off all sensors (proximity, light, motion, camera, mic). Needs the developer tile: Developer options → Quick settings developer tiles → Sensors Off"),
            Triple("camera_access", "Camera access", "Allow apps to use the camera (Android 12+)"),
            Triple("mic_access", "Microphone access", "Allow apps to use the microphone (Android 12+)"),
        ).forEachIndexed { i, (key, title, sub) ->
            if (i > 0) sensorBox.addView(View(this).apply { setBackgroundColor(cLine) },
                LinearLayout.LayoutParams(-1, 1).apply { marginStart = dp(16) })
            val sw = android.widget.Switch(this)
            sw.isChecked = sensorPrefs.getBoolean("sensor.$key", key != "sensors_off")
            sw.isEnabled = key == "sensors_off" || Build.VERSION.SDK_INT >= 31
            var reverting = false
            sw.setOnCheckedChangeListener { _, on ->
                if (reverting) return@setOnCheckedChangeListener
                PhoneControls.handle(this, "this phone", org.json.JSONObject().put("toggle", key).put("enable", on)) { r ->
                    runOnUiThread {
                        if (r.optBoolean("ok")) sensorPrefs.edit().putBoolean("sensor.$key", on).apply()
                        else {
                            reverting = true; sw.isChecked = !on; reverting = false
                            android.widget.Toast.makeText(this, r.optString("error", "Couldn't change $title"),
                                android.widget.Toast.LENGTH_LONG).show()
                        }
                    }
                }
            }
            sensorBox.addView(LinearLayout(this).apply {
                gravity = Gravity.CENTER_VERTICAL
                setPadding(dp(16), dp(12), dp(14), dp(12))
                addView(LinearLayout(context).apply {
                    orientation = LinearLayout.VERTICAL
                    addView(text(title, 15f, cText, bold = true))
                    addView(text(sub, 13f, cSub))
                }, LinearLayout.LayoutParams(0, -2, 1f))
                addView(sw)
            })
        }
        root.addView(sensorBox, params(bottom = 18))

        // Desktops
        root.addView(sectionLabel("Desktops"), params(bottom = 8))
        desktopsBox = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = rounded(cCard, 20f, stroke = cLine)
        }
        root.addView(desktopsBox, params(bottom = 18))

        // This phone
        root.addView(sectionLabel("This phone"), params(bottom = 8))
        val grid = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        val row1 = LinearLayout(this); val row2 = LinearLayout(this)
        listOf(
            Triple("battery", R.drawable.ic_battery, "Battery") to row1,
            Triple("storage", R.drawable.ic_storage, "Storage") to row1,
            Triple("memory", R.drawable.ic_memory, "Memory") to row2,
            Triple("temp", R.drawable.ic_temp, "Temperature") to row2,
        ).forEachIndexed { i, (spec, row) ->
            val tile = StatTile(spec.second, spec.third)
            stats[spec.first] = tile
            row.addView(tile.view, LinearLayout.LayoutParams(0, -2, 1f).apply { if (i % 2 == 0) marginEnd = dp(10) })
        }
        grid.addView(row1, params(bottom = 10)); grid.addView(row2)
        root.addView(grid, params(bottom = 18))

        // Activity (collapsible)
        val activity = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = rounded(cCard, 20f, stroke = cLine)
        }
        val header = LinearLayout(this).apply {
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(16), dp(14), dp(12), dp(14))
            background = ripple(null, 20f)
            addView(text("Activity", 15f, cText, bold = true), LinearLayout.LayoutParams(0, -2, 1f))
            logChevron = ImageView(context).apply {
                setImageResource(R.drawable.ic_expand)
                imageTintList = ColorStateList.valueOf(cSub)
            }
            addView(logChevron, LinearLayout.LayoutParams(dp(24), dp(24)))
            setOnClickListener {
                val open = logBody.visibility != View.VISIBLE
                logBody.visibility = if (open) View.VISIBLE else View.GONE
                logChevron.animate().rotation(if (open) 180f else 0f).setDuration(180).start()
            }
        }
        activity.addView(header)
        logView = text("", 12f, cSub).apply {
            typeface = Typeface.MONOSPACE
            setLineSpacing(0f, 1.15f)
            setTextIsSelectable(true)
        }
        logBody = FrameLayout(this).apply {
            visibility = View.GONE
            setPadding(dp(16), 0, dp(16), dp(14))
            addView(logView)
        }
        activity.addView(logBody)
        root.addView(activity, params(bottom = 16))

        root.addView(text("PearConnect ${packageManager.getPackageInfo(packageName, 0).versionName} · end-to-end TLS",
            12f, cSub).apply { gravity = Gravity.CENTER })
        return root
    }

    // ------------------------------------------------------------------ state → views

    fun refresh() {
        if (!::heroTitle.isInitialized) return
        val e = engine
        val running = e.isRunning
        val links = e.links.toMap()
        val connected = links.isNotEmpty()
        val adapter = (getSystemService(Context.BLUETOOTH_SERVICE) as BluetoothManager).adapter
        val btOn = try { adapter?.isEnabled == true } catch (_: SecurityException) { false }
        val wifiOn = onWifi()
        val viaWifi = links.values.any { "wifi" in it.transports }
        val viaBt = links.values.any { "bluetooth" in it.transports }

        heroCard.background = GradientDrawable(
            GradientDrawable.Orientation.TL_BR,
            when {
                !running -> intArrayOf(0xff6b7280.toInt(), 0xff4b5563.toInt())
                connected -> intArrayOf(0xff38b6ff.toInt(), 0xff0a84ff.toInt(), 0xff5e5ce6.toInt())
                else -> intArrayOf(0xff4a90e2.toInt(), 0xff3b6fd8.toInt(), 0xff5e5ce6.toInt())
            }
        ).apply { cornerRadius = dpf(26f) }

        when {
            !running -> {
                heroTitle.text = "Paused"
                heroSub.text = "Your desktop can't reach this phone. Tap ▶ to resume."
            }
            connected -> {
                heroTitle.text = links.values.joinToString(", ") { it.name }
                heroSub.text = "Connected · " + when {
                    viaWifi && viaBt -> "Wi-Fi + Bluetooth"
                    viaBt -> "Bluetooth"
                    else -> "Wi-Fi"
                }
            }
            e.pairedDesktops().isNotEmpty() -> {
                heroTitle.text = "Looking for your desktop"
                heroSub.text = if (btOn) "Connects automatically when it's nearby — no shared Wi-Fi needed."
                    else "Turn on Bluetooth to connect without Wi-Fi."
            }
            else -> {
                heroTitle.text = "Set up PearConnect"
                heroSub.text = "Scan the QR code on your desktop, or pair the two over Bluetooth."
            }
        }
        pulse.mode = when { !running -> PulseView.Mode.OFF; connected -> PulseView.Mode.SOLID; else -> PulseView.Mode.SEARCHING }

        wifiChip.set(when {
            !running || !wifiOn -> ChipState.OFF to (if (wifiOn) "Wi-Fi" else "Wi-Fi off")
            viaWifi -> ChipState.ACTIVE to "Wi-Fi"
            else -> ChipState.READY to "Wi-Fi"
        })
        btChip.set(when {
            !running || !btOn -> ChipState.OFF to (if (btOn) "Bluetooth" else "Bluetooth off")
            viaBt -> ChipState.ACTIVE to "Bluetooth"
            e.bluetoothReady -> ChipState.READY to "Bluetooth"
            else -> ChipState.OFF to "Bluetooth…"
        })
        pauseButton.setImageResource(if (running) R.drawable.ic_pause else R.drawable.ic_play)
        pauseButton.contentDescription = if (running) "Pause PearConnect" else "Resume PearConnect"

        renderTips(running, connected, btOn)
        renderContinuity()
        renderDesktops(links)
        syncingMedia = true
        mediaSwitches["camera"]?.isChecked = MediaPrefs.camera(this)
        mediaSwitches["mic"]?.isChecked = MediaPrefs.mic(this)
        mediaSwitches["phone_audio"]?.apply {
            isChecked = MediaPrefs.phoneAudio(this@MainActivity) && PhoneAudio.supported()
            isEnabled = PhoneAudio.supported()
        }
        syncingMedia = false
    }

    private fun renderTips(running: Boolean, connected: Boolean, btOn: Boolean) {
        tipsBox.removeAllViews()
        if (!running) return
        if (!engine.hasBluetoothRuntimePermissions()) {
            tipsBox.addView(tip(R.drawable.ic_bluetooth, cAccent, "Allow Nearby devices",
                "Lets PearConnect reach your desktop over Bluetooth when you're not on the same Wi-Fi.", "Allow") {
                engine.startCompanion()
            }, params(bottom = 12))
        } else if (!btOn && !connected) {
            tipsBox.addView(tip(R.drawable.ic_bluetooth, cAccent, "Bluetooth is off",
                "Turn it on so your desktop can connect when it's nearby.", "Turn on") {
                startActivity(Intent(Settings.ACTION_BLUETOOTH_SETTINGS))
            }, params(bottom = 12))
        } else if (!connected) {
            tipsBox.addView(tip(R.drawable.ic_bluetooth, cAccent, "Works without Wi-Fi",
                "Pair this phone with your computer in Bluetooth settings once. After that PearConnect links up whenever they're close.",
                "Bluetooth settings") { startActivity(Intent(Settings.ACTION_BLUETOOTH_SETTINGS)) }, params(bottom = 12))
        }
        if (getSharedPreferences("identity", MODE_PRIVATE).getBoolean("lockWanted", false) && !PhoneActions.canLock(this)) {
            tipsBox.addView(tip(R.drawable.ic_lock, cAccent, "Allow remote lock",
                "Your desktop tried to lock this phone. Allow PearConnect to lock the screen when you ask it to.", "Allow") {
                startActivity(Intent(android.app.admin.DevicePolicyManager.ACTION_ADD_DEVICE_ADMIN)
                    .putExtra(android.app.admin.DevicePolicyManager.EXTRA_DEVICE_ADMIN, PhoneActions.adminComponent(this))
                    .putExtra(android.app.admin.DevicePolicyManager.EXTRA_ADD_EXPLANATION,
                        "Lets the Lock button in PearConnect on your desktop lock this phone's screen."))
            }, params(bottom = 12))
        }
        val pm = getSystemService(Context.POWER_SERVICE) as PowerManager
        if (!pm.isIgnoringBatteryOptimizations(packageName)) {
            tipsBox.addView(tip(R.drawable.ic_battery_saver, cOrange, "Stay connected in the background",
                "Android may stop PearConnect to save battery. Allow it to keep running.", "Allow") {
                try {
                    startActivity(Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, Uri.parse("package:$packageName")))
                } catch (_: Exception) { startActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS)) }
            }, params(bottom = 12))
        }
    }

    private fun renderContinuity() {
        continuityBox.removeAllViews()
        val listenerComponent = android.content.ComponentName(this, PearNotificationListener::class.java)
        val listenerOn = if (Build.VERSION.SDK_INT >= 27)
            getSystemService(android.app.NotificationManager::class.java).isNotificationListenerAccessGranted(listenerComponent)
        else android.provider.Settings.Secure.getString(contentResolver, "enabled_notification_listeners")
            ?.contains(listenerComponent.flattenToString()) == true
        val rows = listOf(
            Triple(R.drawable.ic_bell_badge, "Notifications", "See and reply to phone notifications on your desktop") to
                (listenerOn to { openListenerSettings() }),
            Triple(R.drawable.ic_message, "Messages", "Read and send texts from your desktop") to
                ((engine.sms.canRead() && engine.sms.canSend()) to {
                    requestPermissions(arrayOf(Manifest.permission.READ_SMS, Manifest.permission.SEND_SMS,
                        Manifest.permission.RECEIVE_SMS, Manifest.permission.READ_CONTACTS), REQUEST_SMS)
                }),
            Triple(R.drawable.ic_call, "Calls", "Get incoming calls on your desktop and decline them there") to
                ((engine.callMonitor.canWatch() && engine.callMonitor.canIdentify()) to {
                    requestPermissions(arrayOf(Manifest.permission.READ_PHONE_STATE, Manifest.permission.READ_CALL_LOG,
                        Manifest.permission.ANSWER_PHONE_CALLS, Manifest.permission.READ_CONTACTS), REQUEST_CALLS)
                }),
            Triple(R.drawable.ic_wifi, "Accessibility", "Let your desktop turn on Hotspot, Wi-Fi, Bluetooth and more, and lock or screenshot the phone") to
                ((PearAccessibilityService.instance != null || PearAccessibilityService.isEnabled(this)) to { openAccessibilitySettings() }),
        )
        rows.forEachIndexed { i, (info, state) ->
            val (icon, title, sub) = info
            val (on, enable) = state
            if (i > 0) continuityBox.addView(View(this).apply { setBackgroundColor(cLine) },
                LinearLayout.LayoutParams(-1, 1).apply { marginStart = dp(66) })
            continuityBox.addView(LinearLayout(this).apply {
                gravity = Gravity.CENTER_VERTICAL
                setPadding(dp(14), dp(12), dp(14), dp(12))
                addView(FrameLayout(context).apply {
                    background = rounded(if (on) cGreen else (if (dark) 0xff262d3b.toInt() else 0xffeef1f6.toInt()), 12f)
                    addView(ImageView(context).apply {
                        setImageResource(icon)
                        imageTintList = ColorStateList.valueOf(if (on) 0xffffffff.toInt() else cSub)
                    }, FrameLayout.LayoutParams(dp(20), dp(20), Gravity.CENTER))
                }, LinearLayout.LayoutParams(dp(40), dp(40)).apply { marginEnd = dp(12) })
                addView(LinearLayout(context).apply {
                    orientation = LinearLayout.VERTICAL
                    addView(text(title, 15f, cText, bold = true))
                    addView(text(sub, 13f, cSub))
                }, LinearLayout.LayoutParams(0, -2, 1f))
                if (on) addView(text("On", 14f, cGreen, bold = true).apply { setPadding(dp(10), 0, 0, 0) })
                else addView(text("Turn on", 14f, 0xffffffff.toInt(), bold = true).apply {
                    setPadding(dp(14), dp(7), dp(14), dp(7))
                    background = ripple(rounded(cAccent, 16f), 16f)
                    setOnClickListener { enable() }
                }, LinearLayout.LayoutParams(-2, -2).apply { marginStart = dp(8) })
            })
        }
    }

    private fun openAccessibilitySettings() {
        try { startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS)) } catch (_: Exception) { return }
        android.widget.Toast.makeText(this, "Open PearConnect (may be under Installed apps) and turn it on. If it's greyed out: App info → ⋮ → Allow restricted settings.",
            android.widget.Toast.LENGTH_LONG).show()
    }

    /** Text field saved to SharedPreferences as you type. */
    private fun prefField(label: String, key: String, password: Boolean): View = android.widget.EditText(this).apply {
        hint = label
        textSize = 15f
        setTextColor(cText)
        setHintTextColor(cSub)
        isSingleLine = true
        inputType = android.text.InputType.TYPE_CLASS_TEXT or
            (if (password) android.text.InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD else android.text.InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS)
        if (password) typeface = Typeface.MONOSPACE
        val prefs = getSharedPreferences("identity", MODE_PRIVATE)
        setText(prefs.getString(key, ""))
        addTextChangedListener(object : android.text.TextWatcher {
            override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) = Unit
            override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) = Unit
            override fun afterTextChanged(s: android.text.Editable?) { prefs.edit().putString(key, s?.toString() ?: "").apply() }
        })
    }

    private fun openListenerSettings() {
        val component = android.content.ComponentName(this, PearNotificationListener::class.java)
        val detail = Intent(Settings.ACTION_NOTIFICATION_LISTENER_DETAIL_SETTINGS)
            .putExtra(Settings.EXTRA_NOTIFICATION_LISTENER_COMPONENT_NAME, component.flattenToString())
        try { startActivity(detail) } catch (_: Exception) { startActivity(Intent(Settings.ACTION_NOTIFICATION_LISTENER_SETTINGS)) }
        android.widget.Toast.makeText(this, "Turn on PearConnect. If it's greyed out: App info → ⋮ → Allow restricted settings.",
            android.widget.Toast.LENGTH_LONG).show()
    }

    private fun renderDesktops(links: Map<String, CompanionEngine.Link>) {
        desktopsBox.removeAllViews()
        val known = LinkedHashMap(engine.pairedDesktops())
        links.forEach { (id, l) -> known[id] = l.name }
        if (known.isEmpty()) {
            desktopsBox.addView(text("No desktops yet. Open PearConnect on your pearOS computer to pair.", 14f, cSub).apply {
                setPadding(dp(16), dp(16), dp(16), dp(16))
            })
            return
        }
        known.entries.forEachIndexed { i, (id, name) ->
            if (i > 0) desktopsBox.addView(View(this).apply { setBackgroundColor(cLine) },
                LinearLayout.LayoutParams(-1, 1).apply { marginStart = dp(66) })
            val link = links[id]
            val row = LinearLayout(this).apply {
                gravity = Gravity.CENTER_VERTICAL
                setPadding(dp(14), dp(12), dp(14), dp(12))
                background = ripple(null, 20f)
                setOnLongClickListener { confirmForget(id, name); true }
            }
            row.addView(FrameLayout(this).apply {
                background = rounded(if (link != null) cAccent else (if (dark) 0xff262d3b.toInt() else 0xffeef1f6.toInt()), 14f)
                addView(ImageView(context).apply {
                    setImageResource(R.drawable.ic_laptop)
                    imageTintList = ColorStateList.valueOf(if (link != null) 0xffffffff.toInt() else cSub)
                }, FrameLayout.LayoutParams(dp(22), dp(22), Gravity.CENTER))
            }, LinearLayout.LayoutParams(dp(40), dp(40)).apply { marginEnd = dp(12) })
            row.addView(LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                addView(text(name, 15f, cText, bold = true))
                val status = if (link == null) "Not nearby" else "Connected · " + link.transports.sorted()
                    .joinToString(" + ") { if (it == "bluetooth") "Bluetooth" else "Wi-Fi" }
                addView(text(status, 13f, if (link != null) cGreen else cSub))
            }, LinearLayout.LayoutParams(0, -2, 1f))
            row.addView(View(this).apply {
                background = GradientDrawable().apply { shape = GradientDrawable.OVAL; setColor(if (link != null) cGreen else cLine) }
            }, LinearLayout.LayoutParams(dp(10), dp(10)))
            desktopsBox.addView(row)
        }
    }

    private fun confirmForget(id: String, name: String) {
        AlertDialog.Builder(this)
            .setTitle("Forget $name?")
            .setMessage("You'll need to approve this desktop again the next time it connects.")
            .setNegativeButton("Cancel", null)
            .setPositiveButton("Forget") { _, _ -> engine.forget(id) }
            .show()
    }

    fun appendLog(m: String) {
        if (!::logView.isInitialized) return
        logView.text = "${logView.text}\n$m".trim().takeLast(9000)
    }

    private fun refreshPhoneHealth() {
        workers.execute {
            try {
                val h = DeviceHealth.collect(this)
                runOnUiThread {
                    val level = h.optInt("batteryLevel", -1)
                    stats["battery"]?.set(if (level >= 0) "$level%" else "—",
                        if (h.optBoolean("isCharging")) "Charging" else "Battery", level)
                    val used = h.optDouble("storageUsedGb"); val total = h.optDouble("storageTotalGb")
                    stats["storage"]?.set("%.0f GB".format(total - used), "free of %.0f GB".format(total),
                        if (total > 0) (used / total * 100).toInt() else -1)
                    val ramUsed = h.optLong("ramUsedMb"); val ramTotal = h.optLong("ramTotalMb")
                    stats["memory"]?.set("%.1f GB".format(ramUsed / 1024.0), "used of %.0f GB".format(ramTotal / 1024.0),
                        if (ramTotal > 0) (ramUsed * 100 / ramTotal).toInt() else -1)
                    val t = if (!h.isNull("batteryTempC")) h.optDouble("batteryTempC")
                        else if (!h.isNull("cpuTempC")) h.optDouble("cpuTempC") else Double.NaN
                    stats["temp"]?.set(if (t.isNaN()) "—" else "%.0f°C".format(t), "Battery temp",
                        if (t.isNaN()) -1 else (t.coerceIn(0.0, 60.0) / 60 * 100).toInt())
                }
            } catch (_: Exception) {}
        }
    }

    private fun onWifi(): Boolean = try {
        val cm = getSystemService(ConnectivityManager::class.java)
        cm.allNetworks.any { n -> cm.getNetworkCapabilities(n)?.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) == true }
    } catch (_: Exception) { false }

    private fun togglePaused() {
        if (engine.isRunning) {
            CompanionKeepAliveService.stop(this)
            engine.stopCompanion()
        } else CompanionKeepAliveService.start(this)
        handler.postDelayed({ refresh() }, 300)
    }

    // ------------------------------------------------------------------ actions

    private fun sendClipboard() {
        val clip = getSystemService(android.content.ClipboardManager::class.java).primaryClip
        val text = clip?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.coerceToText(this)?.toString().orEmpty()
        if (text.isBlank()) { android.widget.Toast.makeText(this, "Clipboard is empty", android.widget.Toast.LENGTH_SHORT).show(); return }
        engine.sendClipboard(text)
        android.widget.Toast.makeText(this, "Sent to your desktop's clipboard", android.widget.Toast.LENGTH_SHORT).show()
    }

    private fun pickFile() {
        startActivityForResult(Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE); type = "*/*"
        }, REQUEST_PICK)
    }

    private fun scanPairQr() {
        IntentIntegrator(this)
            .setPrompt("Scan the PearConnect QR code shown on your desktop")
            .setBeepEnabled(false)
            .setOrientationLocked(false)
            .setDesiredBarcodeFormats(listOf(IntentIntegrator.QR_CODE))
            .initiateScan()
    }

    @Deprecated("ZXing capture activity returns through onActivityResult")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        if (requestCode == REQUEST_PICK) {
            if (resultCode == RESULT_OK) data?.data?.let { engine.sendUri(it) }
            return
        }
        val result = IntentIntegrator.parseActivityResult(requestCode, resultCode, data)
        if (result != null) {
            val qr = result.contents?.let(PairQr::parse)
            if (qr == null) { if (result.contents != null) engine.note("That QR code is not a valid PearConnect pairing code") }
            else engine.pairFromQr(qr)
            return
        }
        super.onActivityResult(requestCode, resultCode, data)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        if (intent.action == Intent.ACTION_SEND) engine.handleShareIntent(intent)
    }

    @Deprecated("Legacy Activity permission callback")
    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<out String>, grantResults: IntArray) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        engine.onPermissionResult(requestCode, grantResults)
        if (requestCode == REQUEST_SMS || requestCode == REQUEST_CALLS) {
            engine.permissionsChanged()
            if (requestCode == REQUEST_SMS && engine.sms.canRead()) Thread { engine.sms.sendConversations() }.start()
            if (grantResults.any { it != PackageManager.PERMISSION_GRANTED })
                android.widget.Toast.makeText(this, "If Android blocked it: App info → ⋮ → Allow restricted settings, then try again.",
                    android.widget.Toast.LENGTH_LONG).show()
        }
        refresh()
    }

    override fun onDestroy() {
        if (engine.ui === this) engine.ui = null
        pulse.mode = PulseView.Mode.OFF
        workers.shutdownNow()
        super.onDestroy()
    }

    // ------------------------------------------------------------------ components

    private inner class Chip(icon: Int) {
        val icon = ImageView(this@MainActivity).apply { setImageResource(icon) }
        val label = text("", 13f, 0xffffffff.toInt(), bold = true)
        val view = LinearLayout(this@MainActivity).apply {
            gravity = Gravity.CENTER
            setPadding(dp(12), dp(9), dp(12), dp(9))
            addView(this@Chip.icon, LinearLayout.LayoutParams(dp(16), dp(16)).apply { marginEnd = dp(6) })
            addView(label)
        }
        fun set(s: Pair<ChipState, String>) {
            val (state, text) = s
            val fg = when (state) { ChipState.ACTIVE -> 0xff0a6fd8.toInt(); ChipState.READY -> 0xffffffff.toInt(); ChipState.OFF -> 0x99ffffff.toInt() }
            view.background = rounded(when (state) {
                ChipState.ACTIVE -> 0xffffffff.toInt(); ChipState.READY -> 0x33ffffff; ChipState.OFF -> 0x14ffffff
            }, 18f)
            label.setTextColor(fg)
            label.text = if (state == ChipState.ACTIVE) "$text ✓" else text
            icon.imageTintList = ColorStateList.valueOf(fg)
        }
    }

    private inner class StatTile(icon: Int, title: String) {
        private val value = text("—", 20f, cText, bold = true)
        private val caption = text(title, 12f, cSub)
        private val bar = ProgressBar(this@MainActivity, null, android.R.attr.progressBarStyleHorizontal).apply {
            max = 100
            progressTintList = ColorStateList.valueOf(cAccent)
            progressBackgroundTintList = ColorStateList.valueOf(cLine)
        }
        val view = LinearLayout(this@MainActivity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(14), dp(14), dp(14), dp(12))
            background = rounded(cCard, 20f, stroke = cLine)
            addView(ImageView(context).apply {
                setImageResource(icon)
                imageTintList = ColorStateList.valueOf(cAccent)
            }, LinearLayout.LayoutParams(dp(20), dp(20)).apply { bottomMargin = dp(8) })
            addView(value)
            addView(caption)
            addView(bar, LinearLayout.LayoutParams(-1, dp(4)).apply { topMargin = dp(10) })
        }
        fun set(v: String, c: String, percent: Int) {
            value.text = v; caption.text = c
            bar.visibility = if (percent < 0) View.INVISIBLE else View.VISIBLE
            bar.progress = percent.coerceIn(0, 100)
        }
    }

    private fun actionTile(icon: Int, label: String, onClick: () -> Unit): View = LinearLayout(this).apply {
        orientation = LinearLayout.VERTICAL
        gravity = Gravity.CENTER
        setPadding(dp(4), dp(14), dp(4), dp(12))
        background = ripple(rounded(cCard, 20f, stroke = cLine), 20f)
        isClickable = true
        setOnClickListener { onClick() }
        addView(FrameLayout(context).apply {
            background = rounded(if (dark) 0xff1d2a40.toInt() else 0xffe8f2ff.toInt(), 14f)
            addView(ImageView(context).apply {
                setImageResource(icon)
                imageTintList = ColorStateList.valueOf(cAccent)
            }, FrameLayout.LayoutParams(dp(22), dp(22), Gravity.CENTER))
        }, LinearLayout.LayoutParams(dp(42), dp(42)).apply { bottomMargin = dp(8) })
        addView(text(label, 13f, cText, bold = true).apply { gravity = Gravity.CENTER })
    }

    private fun tip(icon: Int, tint: Int, title: String, body: String, action: String, onClick: () -> Unit): View =
        LinearLayout(this).apply {
            setPadding(dp(14), dp(14), dp(14), dp(14))
            background = rounded(cCard, 20f, stroke = cLine)
            addView(FrameLayout(context).apply {
                background = rounded((tint and 0x00ffffff) or 0x22000000, 12f)
                addView(ImageView(context).apply {
                    setImageResource(icon); imageTintList = ColorStateList.valueOf(tint)
                }, FrameLayout.LayoutParams(dp(20), dp(20), Gravity.CENTER))
            }, LinearLayout.LayoutParams(dp(36), dp(36)).apply { marginEnd = dp(12) })
            addView(LinearLayout(context).apply {
                orientation = LinearLayout.VERTICAL
                addView(text(title, 15f, cText, bold = true))
                addView(text(body, 13f, cSub).apply { setPadding(0, dp(2), 0, dp(8)); setLineSpacing(0f, 1.1f) })
                addView(text(action, 14f, tint, bold = true).apply {
                    setPadding(0, dp(4), 0, dp(2))
                    setOnClickListener { onClick() }
                })
            }, LinearLayout.LayoutParams(0, -2, 1f))
        }

    private fun sectionLabel(t: String) = text(t, 17f, cText, bold = true).apply { setPadding(dp(4), 0, 0, 0) }

    private fun text(t: String, size: Float, color: Int, bold: Boolean = false) = TextView(this).apply {
        text = t
        textSize = size
        setTextColor(color)
        if (bold) typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)
    }

    private fun rounded(color: Int, radiusDp: Float, stroke: Int? = null) = GradientDrawable().apply {
        setColor(color)
        cornerRadius = dpf(radiusDp)
        if (stroke != null && !dark) setStroke(1, stroke)
    }

    private fun ripple(content: android.graphics.drawable.Drawable?, radiusDp: Float) = RippleDrawable(
        ColorStateList.valueOf(if (dark) 0x33ffffff else 0x1f0a84ff),
        content, rounded(0xffffffff.toInt(), radiusDp)
    )

    private fun params(bottom: Int = 0, top: Int = 0) = LinearLayout.LayoutParams(-1, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
        bottomMargin = dp(bottom); topMargin = dp(top)
    }

    private fun dp(v: Int) = (v * resources.displayMetrics.density).toInt()
    private fun dpf(v: Float) = v * resources.displayMetrics.density

    /** Radar-style rings behind the laptop glyph: animated while searching, solid when linked. */
    class PulseView(ctx: Context) : View(ctx) {
        enum class Mode { SEARCHING, SOLID, OFF }
        private val paint = Paint(Paint.ANTI_ALIAS_FLAG)
        private var phase = 0f
        private val anim = ValueAnimator.ofFloat(0f, 1f).apply {
            duration = 2200; repeatCount = ValueAnimator.INFINITE; interpolator = LinearInterpolator()
            addUpdateListener { phase = it.animatedValue as Float; invalidate() }
        }
        var mode = Mode.SEARCHING
            set(v) {
                field = v
                if (v == Mode.SEARCHING) { if (!anim.isStarted) anim.start() } else anim.cancel()
                invalidate()
            }

        override fun onDetachedFromWindow() { anim.cancel(); super.onDetachedFromWindow() }

        override fun onDraw(canvas: Canvas) {
            val cx = width / 2f; val cy = height / 2f; val r = minOf(cx, cy)
            paint.style = Paint.Style.FILL
            if (mode == Mode.SEARCHING) {
                for (i in 0 until 2) {
                    val p = (phase + i * 0.5f) % 1f
                    paint.color = 0xffffffff.toInt(); paint.alpha = ((1 - p) * 70).toInt()
                    canvas.drawCircle(cx, cy, r * (0.55f + 0.45f * p), paint)
                }
            } else if (mode == Mode.SOLID) {
                paint.color = 0xffffffff.toInt(); paint.alpha = 40
                canvas.drawCircle(cx, cy, r, paint)
            }
            paint.color = 0xffffffff.toInt(); paint.alpha = if (mode == Mode.OFF) 40 else 60
            canvas.drawCircle(cx, cy, r * 0.58f, paint)
            if (mode == Mode.SOLID) {
                paint.color = 0xff30d158.toInt(); paint.alpha = 255
                canvas.drawCircle(cx + r * 0.42f, cy + r * 0.42f, r * 0.16f, paint)
            }
        }
    }

    companion object {
        private const val REQUEST_PICK = 210
        private const val REQUEST_SMS = 211
        private const val REQUEST_CALLS = 212
    }
}

package xyz.pearos.pearconnect

import android.Manifest
import android.app.Activity
import android.app.AlertDialog
import android.bluetooth.BluetoothManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.res.ColorStateList
import android.content.res.Configuration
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
import android.widget.FrameLayout
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ProgressBar
import android.widget.ScrollView
import android.widget.Switch
import android.widget.TextView
import android.widget.Toast
import com.google.zxing.integration.android.IntentIntegrator
import java.util.concurrent.Executors

/**
 * PearConnect home screen, laid out per docs/ui-spec.md: device card, Home quick actions,
 * Communicate / Share / Continuity sections, Settings. Networking lives in CompanionEngine
 * inside CompanionKeepAliveService.
 */
class MainActivity : Activity() {
    private val engine get() = CompanionKeepAliveService.engine(this)
    private val workers = Executors.newSingleThreadExecutor()
    private val handler = Handler(Looper.getMainLooper())

    private val dark by lazy {
        (resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK) == Configuration.UI_MODE_NIGHT_YES
    }
    private val cBg get() = if (dark) 0xff000000.toInt() else 0xfff2f2f7.toInt()
    private val cCard get() = if (dark) 0xff1c1c1e.toInt() else 0xffffffff.toInt()
    private val cText get() = if (dark) 0xfff5f5f7.toInt() else 0xff1d1d1f.toInt()
    private val cSub get() = if (dark) 0xff98989d.toInt() else 0xff6e6e73.toInt()
    private val cLine get() = if (dark) 0xff38383a.toInt() else 0xffe5e5ea.toInt()
    private val cMuted get() = if (dark) 0xff2c2c2e.toInt() else 0xffe9e9ee.toInt()
    private val cAccent get() = if (dark) 0xff0a84ff.toInt() else 0xff007aff.toInt()

    // Spec tile colours
    private val tGrey = 0xff8e8e93.toInt()
    private val tGreen = 0xff30d158.toInt()
    private val tRed = 0xffff453a.toInt()
    private val tBlue = 0xff0a84ff.toInt()
    private val tIndigo = 0xff5e5ce6.toInt()
    private val tTeal = 0xff64d2ff.toInt()
    private val tOrange = 0xffff9f0a.toInt()
    private val tPink = 0xffff375f.toInt()

    // Device card
    private lateinit var deviceTile: FrameLayout
    private lateinit var deviceTitle: TextView
    private lateinit var deviceSub: TextView
    private lateinit var statusPill: TextView
    private lateinit var batteryText: TextView
    private lateinit var linkText: TextView
    private lateinit var lastNote: TextView
    private lateinit var pauseButton: ImageView

    private lateinit var tipsBox: LinearLayout
    private lateinit var desktopsBox: LinearLayout
    private lateinit var logView: TextView
    private lateinit var logEmpty: View
    private lateinit var logBody: View
    private lateinit var logChevron: ImageView
    private lateinit var runSwitch: Switch
    private val stats = HashMap<String, StatTile>()
    private val mediaSwitches = HashMap<String, Switch>()
    /** Actions that need a connected desktop: dimmed while offline, tap explains why. */
    private val linkedActions = ArrayList<View>()
    /** Rows whose trailing "On" / "Turn on" reflects a permission. */
    private val permRows = ArrayList<PermRow>()
    private var syncingSwitches = false
    private var connected = false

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
                content.setPadding(dp(16), top + dp(12), dp(16), bottom + dp(24))
                insets
            }
        })
        engine.ui = this
        val log = synchronized(engine.logText) { engine.logText.toString().trim() }
        logView.text = log
        log.lineSequence().lastOrNull { it.isNotBlank() }?.let { lastNote.text = it }
        safe("Notification permission") {
            if (Build.VERSION.SDK_INT >= 33 &&
                checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED)
                requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 103)
        }
        // Auto-connect: the foreground service keeps every transport listening/announcing.
        safe("Starting PearConnect") { CompanionKeepAliveService.start(this) }
        if (intent?.action == Intent.ACTION_SEND) safe("Sharing") { engine.handleShareIntent(intent); toast("Sending to your desktop…") }
    }

    override fun onResume() {
        super.onResume()
        engine.ui = this
        safe(null) { if (PhoneActions.isRinging()) PhoneActions.stopRing(this) }
        safe(null) { if (engine.isRunning) CompanionKeepAliveService.start(this) }  // re-acquire camera/mic service types while visible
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
        val root = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }

        root.addView(text("PearConnect", 30f, cText, bold = true).apply { setPadding(dp(4), dp(4), 0, 0) },
            params(bottom = 12))
        root.addView(buildDeviceCard(), params(bottom = 12))

        tipsBox = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        root.addView(tipsBox)

        // Home: quick actions
        root.addView(sectionLabel("Home"), params(top = 8, bottom = 8))
        val actions = LinearLayout(this)
        val specs = listOf(
            Triple(R.drawable.ic_ping, "Ping", true) to { pingDesktop() },
            Triple(R.drawable.ic_send, "Send file", true) to { pickFile() },
            Triple(R.drawable.ic_clipboard, "Clipboard", true) to { sendClipboard() },
            Triple(R.drawable.ic_qr, "Pair", false) to { scanPairQr() },
        )
        specs.forEachIndexed { i, (spec, action) ->
            val (icon, label, needsLink) = spec
            val tile = actionTile(icon, label, if (needsLink) tBlue else tGrey, needsLink, action)
            if (needsLink) linkedActions += tile
            actions.addView(tile, LinearLayout.LayoutParams(0, -2, 1f).apply { if (i < specs.size - 1) marginEnd = dp(8) })
        }
        root.addView(actions, params(bottom = 8))

        // Communicate
        root.addView(sectionLabel("Communicate"), params(top = 14, bottom = 8))
        val comm = card()
        addRow(comm, permRow(R.drawable.ic_message, tGreen, "Messages", "Read and send texts from your desktop",
            { engine.sms.canRead() && engine.sms.canSend() }) {
            requestPermissions(arrayOf(Manifest.permission.READ_SMS, Manifest.permission.SEND_SMS,
                Manifest.permission.RECEIVE_SMS, Manifest.permission.READ_CONTACTS), REQUEST_SMS)
        })
        addRow(comm, permRow(R.drawable.ic_call, tGreen, "Calls", "Incoming calls and call history on your desktop",
            { engine.callMonitor.canWatch() && engine.callMonitor.canIdentify() }) {
            requestPermissions(arrayOf(Manifest.permission.READ_PHONE_STATE, Manifest.permission.READ_CALL_LOG,
                Manifest.permission.ANSWER_PHONE_CALLS, Manifest.permission.READ_CONTACTS), REQUEST_CALLS)
        })
        addRow(comm, permRow(R.drawable.ic_bell_badge, tRed, "Notifications", "See and reply to them on your desktop",
            { listenerEnabled() }) { openListenerSettings() })
        root.addView(comm, params(bottom = 8))

        // Share
        root.addView(sectionLabel("Share"), params(top = 14, bottom = 8))
        val share = card()
        addRow(share, navRow(R.drawable.ic_send, tBlue, "PearDrop", "Send a file to your desktop", needsLink = true) { pickFile() }
            .also { linkedActions += it })
        addRow(share, navRow(R.drawable.ic_sync, tIndigo, "PearSync", "Pick folders to sync in PearConnect on your desktop",
            chevron = false, onClick = null))
        addRow(share, navRow(R.drawable.ic_clipboard, tTeal, "Clipboard", "Send what you copied to your desktop", needsLink = true) { sendClipboard() }
            .also { linkedActions += it })
        root.addView(share, params(bottom = 8))

        // Continuity
        root.addView(sectionLabel("Continuity"), params(top = 14, bottom = 8))
        val media = card()
        addRow(media, mediaRow("camera", R.drawable.ic_videocam, tOrange, "Camera", "Use this phone as your desktop's webcam"))
        addRow(media, mediaRow("mic", R.drawable.ic_mic, tOrange, "Microphone", "Use this phone as your desktop's mic"))
        addRow(media, mediaRow("phone_audio", R.drawable.ic_speaker, tPink, "Phone sound",
            if (PhoneAudio.supported()) "Play this phone's sound on your desktop" else "Needs Android 10 or later"))
        root.addView(media, params(bottom = 10))

        root.addView(caption("Phone Controls"), params(top = 6, bottom = 6))
        val controls = card()
        addRow(controls, permRow(R.drawable.ic_accessibility, tGrey, "Remote control",
            "Lets your desktop switch Hotspot, Wi-Fi, Bluetooth and more",
            { PearAccessibilityService.instance != null || PearAccessibilityService.isEnabled(this) }) { openAccessibilitySettings() })
        sensorRows().forEach { addRow(controls, it) }
        root.addView(controls, params(bottom = 10))

        root.addView(caption("Network & Bluetooth"), params(top = 6, bottom = 6))
        val net = card()
        addRow(net, LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(14), dp(12), dp(14), dp(10))
            addView(LinearLayout(context).apply {
                gravity = Gravity.CENTER_VERTICAL
                addView(iconTile(R.drawable.ic_hotspot, tBlue), LinearLayout.LayoutParams(dp(36), dp(36)).apply { marginEnd = dp(12) })
                addView(LinearLayout(context).apply {
                    orientation = LinearLayout.VERTICAL
                    addView(text("Hotspot", 16f, cText))
                    addView(text("Your desktop joins it by itself. Type them exactly as in hotspot settings.", 13f, cSub))
                }, LinearLayout.LayoutParams(0, -2, 1f))
            })
            addView(prefField("Hotspot name", PhoneActions.PREF_HOTSPOT_SSID, password = false), params(top = 8))
            addView(prefField("Hotspot password", PhoneActions.PREF_HOTSPOT_PSK, password = true), params(top = 6))
        })
        addRow(net, navRow(R.drawable.ic_bluetooth, tBlue, "Bluetooth", "Pair once to connect without Wi-Fi") {
            startActivity(Intent(Settings.ACTION_BLUETOOTH_SETTINGS))
        })
        root.addView(net, params(bottom = 8))

        // Settings
        root.addView(sectionLabel("Settings"), params(top = 14, bottom = 8))
        root.addView(caption("Paired desktops"), params(bottom = 6))
        desktopsBox = card()
        root.addView(desktopsBox, params(bottom = 10))

        val settings = card()
        runSwitch = Switch(this).apply {
            setOnCheckedChangeListener { _, on -> if (!syncingSwitches) setRunning(on) }
        }
        addRow(settings, row(R.drawable.ic_settings, tGrey, "PearConnect on", "Stay reachable by your desktop", runSwitch))
        addRow(settings, navRow(R.drawable.ic_qr, tGrey, "Pair with QR code", "Scan the code shown on your desktop") { scanPairQr() })
        addRow(settings, permRow(R.drawable.ic_battery_saver, tGrey, "Run in background", "Stop Android from closing PearConnect",
            { (getSystemService(Context.POWER_SERVICE) as PowerManager).isIgnoringBatteryOptimizations(packageName) }) { requestBatteryExemption() })
        addRow(settings, permRow(R.drawable.ic_lock, tGrey, "Remote lock", "Let your desktop lock this phone",
            { PhoneActions.canLock(this) }) { requestDeviceAdmin() })
        addRow(settings, navRow(R.drawable.ic_info, tGrey, "App permissions", "Open Android's settings for PearConnect") {
            startActivity(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.parse("package:$packageName")))
        })
        root.addView(settings, params(bottom = 10))

        root.addView(caption("This phone"), params(top = 6, bottom = 6))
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
        root.addView(grid, params(bottom = 12))

        root.addView(buildActivityCard(), params(bottom = 16))

        val version = try { packageManager.getPackageInfo(packageName, 0).versionName } catch (_: Exception) { "" }
        root.addView(text("PearConnect $version · end-to-end TLS", 12f, cSub).apply { gravity = Gravity.CENTER })
        return root
    }

    private fun buildDeviceCard(): View {
        val cardView = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(16), dp(16), dp(12), dp(14))
            background = rounded(cCard, 20f, stroke = cLine)
        }
        val top = LinearLayout(this).apply { gravity = Gravity.CENTER_VERTICAL }
        deviceTile = FrameLayout(this).apply {
            addView(ImageView(context).apply {
                setImageResource(R.drawable.ic_laptop)
                imageTintList = ColorStateList.valueOf(0xffffffff.toInt())
            }, FrameLayout.LayoutParams(dp(28), dp(28), Gravity.CENTER))
        }
        top.addView(deviceTile, LinearLayout.LayoutParams(dp(52), dp(52)).apply { marginEnd = dp(14) })
        top.addView(LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            deviceTitle = text("", 19f, cText, bold = true).apply { maxLines = 1; ellipsize = android.text.TextUtils.TruncateAt.END }
            statusPill = text("", 12f, 0xffffffff.toInt(), bold = true).apply { setPadding(dp(10), dp(3), dp(10), dp(4)) }
            addView(deviceTitle)
            addView(statusPill, LinearLayout.LayoutParams(-2, -2).apply { topMargin = dp(5) })
        }, LinearLayout.LayoutParams(0, -2, 1f))
        pauseButton = ImageView(this).apply {
            setPadding(dp(10), dp(10), dp(10), dp(10))
            background = ripple(rounded(cMuted, 22f), 22f)
            imageTintList = ColorStateList.valueOf(cText)
            setOnClickListener { safe("Pause") { setRunning(!engine.isRunning) } }
        }
        top.addView(pauseButton, LinearLayout.LayoutParams(dp(44), dp(44)))
        cardView.addView(top)

        deviceSub = text("", 14f, cSub).apply { setLineSpacing(0f, 1.1f) }
        cardView.addView(deviceSub, params(top = 12))

        val meta = LinearLayout(this).apply { gravity = Gravity.CENTER_VERTICAL }
        batteryText = metaChip(meta, R.drawable.ic_battery)
        linkText = metaChip(meta, R.drawable.ic_wifi)
        cardView.addView(meta, params(top = 10))

        lastNote = text("", 12f, cSub).apply { maxLines = 2; ellipsize = android.text.TextUtils.TruncateAt.END }
        cardView.addView(lastNote, params(top = 8))
        return cardView
    }

    private fun metaChip(parent: LinearLayout, icon: Int): TextView {
        val label = text("—", 13f, cSub)
        parent.addView(LinearLayout(this).apply {
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(8), dp(5), dp(10), dp(5))
            background = rounded(cMuted, 12f)
            addView(ImageView(context).apply {
                setImageResource(icon); imageTintList = ColorStateList.valueOf(cSub)
            }, LinearLayout.LayoutParams(dp(15), dp(15)).apply { marginEnd = dp(5) })
            addView(label)
        }, LinearLayout.LayoutParams(-2, -2).apply { marginEnd = dp(8) })
        return label
    }

    private fun buildActivityCard(): View {
        val activity = card()
        val header = LinearLayout(this).apply {
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(14), dp(10), dp(12), dp(10))
            background = ripple(null, 16f)
            addView(iconTile(R.drawable.ic_history, tGrey), LinearLayout.LayoutParams(dp(36), dp(36)).apply { marginEnd = dp(12) })
            addView(text("Activity", 16f, cText), LinearLayout.LayoutParams(0, -2, 1f))
            logChevron = ImageView(context).apply {
                setImageResource(R.drawable.ic_expand)
                imageTintList = ColorStateList.valueOf(cSub)
            }
            addView(logChevron, LinearLayout.LayoutParams(dp(24), dp(24)))
            setOnClickListener {
                val open = logBody.visibility != View.VISIBLE
                logBody.visibility = if (open) View.VISIBLE else View.GONE
                logChevron.animate().rotation(if (open) 180f else 0f).setDuration(180).start()
                updateLogEmpty()
            }
        }
        activity.addView(header)
        logView = text("", 12f, cSub).apply {
            typeface = Typeface.MONOSPACE
            setLineSpacing(0f, 1.15f)
            setTextIsSelectable(true)
        }
        logEmpty = emptyState(R.drawable.ic_history, "No activity yet")
        logBody = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            visibility = View.GONE
            setPadding(dp(16), 0, dp(16), dp(14))
            addView(logView); addView(logEmpty)
        }
        activity.addView(logBody)
        return activity
    }

    // ------------------------------------------------------------------ state → views

    fun refresh() {
        if (!::deviceTitle.isInitialized) return
        try { render() } catch (e: Exception) { android.util.Log.w("PearConnect", "refresh failed", e) }
    }

    private fun render() {
        val e = engine
        val running = e.isRunning
        val links = e.links.toMap()
        connected = running && links.isNotEmpty()
        val paired = e.pairedDesktops()
        val btOn = try {
            (getSystemService(Context.BLUETOOTH_SERVICE) as BluetoothManager).adapter?.isEnabled == true
        } catch (_: Exception) { false }
        val wifiOn = onWifi()
        val transports = links.values.flatMap { it.transports }.toSet()

        // Device card
        val (pillText, pillColor) = when {
            connected -> "Connected · ${transportLabel(transports)}" to tGreen
            !running -> "Offline: paused" to tGrey
            paired.isNotEmpty() -> "Connecting…" to tOrange
            else -> "Offline: not paired" to tGrey
        }
        statusPill.text = pillText
        statusPill.background = rounded(pillColor, 11f)
        deviceTile.background = rounded(if (connected) tBlue else tGrey, 13f)
        deviceTitle.text = when {
            connected -> links.values.joinToString(", ") { it.name }
            paired.isNotEmpty() -> paired.values.first()
            else -> "No desktop yet"
        }
        deviceSub.text = when {
            connected -> "Ready. Files, clipboard, calls and notifications flow both ways."
            !running -> "PearConnect is paused. Your desktop can't reach this phone. Tap ▶ to resume."
            paired.isNotEmpty() -> if (btOn || wifiOn) "Looking for your desktop. Make sure PearConnect is open on it and it's nearby."
                else "Turn on Wi-Fi or Bluetooth so your desktop can find this phone."
            else -> "Open PearConnect on your pearOS computer and scan its QR code with Pair."
        }
        linkText.text = listOf(
            if (!wifiOn) "Wi-Fi off" else if ("wifi" in transports) "Wi-Fi ✓" else "Wi-Fi",
            if (!btOn) "Bluetooth off" else if ("bluetooth" in transports) "Bluetooth ✓" else if (e.bluetoothReady) "Bluetooth" else "Bluetooth…",
        ).joinToString(" · ")
        pauseButton.setImageResource(if (running) R.drawable.ic_pause else R.drawable.ic_play)
        pauseButton.contentDescription = if (running) "Pause PearConnect" else "Resume PearConnect"

        linkedActions.forEach { it.alpha = if (connected) 1f else 0.45f }
        permRows.forEach { it.update() }
        renderTips(running, connected, btOn)
        renderDesktops(links)

        syncingSwitches = true
        runSwitch.isChecked = running
        mediaSwitches["camera"]?.isChecked = MediaPrefs.camera(this)
        mediaSwitches["mic"]?.isChecked = MediaPrefs.mic(this)
        mediaSwitches["phone_audio"]?.apply {
            isChecked = MediaPrefs.phoneAudio(this@MainActivity) && PhoneAudio.supported()
            isEnabled = PhoneAudio.supported()
        }
        syncingSwitches = false
    }

    private fun transportLabel(t: Set<String>): String = when {
        "usb" in t -> "USB"
        "wifi" in t -> "Wi-Fi"
        "bluetooth" in t -> "Bluetooth"
        "relay" in t -> "Relay"
        else -> t.firstOrNull()?.replaceFirstChar { it.uppercase() } ?: "Wi-Fi"
    }

    /** Only the things blocking a connection show up here; other permissions live in their rows. */
    private fun renderTips(running: Boolean, connected: Boolean, btOn: Boolean) {
        tipsBox.removeAllViews()
        if (!running) return
        if (!engine.hasBluetoothRuntimePermissions()) {
            tipsBox.addView(tip(R.drawable.ic_bluetooth, tBlue, "Allow Nearby devices",
                "Lets PearConnect reach your desktop over Bluetooth when you're not on the same Wi-Fi.", "Allow") {
                engine.startCompanion()
            }, params(bottom = 10))
        } else if (!btOn && !connected) {
            tipsBox.addView(tip(R.drawable.ic_bluetooth, tBlue, "Bluetooth is off",
                "Turn it on so your desktop can connect when it's nearby.", "Turn on") {
                startActivity(Intent(Settings.ACTION_BLUETOOTH_SETTINGS))
            }, params(bottom = 10))
        }
        if (getSharedPreferences("identity", MODE_PRIVATE).getBoolean("lockWanted", false) && !PhoneActions.canLock(this)) {
            tipsBox.addView(tip(R.drawable.ic_lock, tBlue, "Allow remote lock",
                "Your desktop tried to lock this phone. Allow PearConnect to lock the screen when you ask it to.", "Allow") {
                requestDeviceAdmin()
            }, params(bottom = 10))
        }
        val pm = getSystemService(Context.POWER_SERVICE) as PowerManager
        if (!pm.isIgnoringBatteryOptimizations(packageName)) {
            tipsBox.addView(tip(R.drawable.ic_battery_saver, tOrange, "Stay connected in the background",
                "Android may stop PearConnect to save battery. Allow it to keep running.", "Allow") {
                requestBatteryExemption()
            }, params(bottom = 10))
        }
    }

    private fun renderDesktops(links: Map<String, CompanionEngine.Link>) {
        desktopsBox.removeAllViews()
        val known = LinkedHashMap(engine.pairedDesktops())
        links.forEach { (id, l) -> known[id] = l.name }
        if (known.isEmpty()) {
            desktopsBox.addView(emptyState(R.drawable.ic_laptop, "No desktops yet. Tap Pair and scan the QR code on your desktop."))
            return
        }
        known.entries.forEach { (id, name) ->
            val link = links[id]
            val status = if (link == null) (if (engine.isRunning) "Not nearby" else "Paused")
                else "Connected · " + link.transports.sorted().joinToString(" + ") { transportLabel(setOf(it)) }
            val r = row(R.drawable.ic_laptop, if (link != null) tBlue else tGrey, name, status,
                ImageView(this).apply {
                    setImageResource(R.drawable.ic_chevron); imageTintList = ColorStateList.valueOf(cSub)
                    layoutParams = LinearLayout.LayoutParams(dp(22), dp(22))
                })
            r.background = ripple(null, 16f)
            r.setOnClickListener { safe("Desktop") { confirmForget(id, name) } }
            r.setOnLongClickListener { safe("Desktop") { confirmForget(id, name) }; true }
            addRow(desktopsBox, r)
        }
    }

    private fun confirmForget(id: String, name: String) {
        AlertDialog.Builder(this)
            .setTitle("Forget $name?")
            .setMessage("You'll need to pair this desktop again the next time it connects.")
            .setNegativeButton("Cancel", null)
            .setPositiveButton("Forget") { _, _ -> safe("Forget") { engine.forget(id); toast("Forgot $name") } }
            .show()
    }

    fun appendLog(m: String) {
        if (!::logView.isInitialized) return
        logView.text = "${logView.text}\n$m".trim().takeLast(9000)
        if (m.isNotBlank()) lastNote.text = m
        updateLogEmpty()
    }

    private fun updateLogEmpty() {
        val empty = logView.text.isNullOrBlank()
        logView.visibility = if (empty) View.GONE else View.VISIBLE
        logEmpty.visibility = if (empty) View.VISIBLE else View.GONE
    }

    private fun refreshPhoneHealth() {
        if (workers.isShutdown) return
        workers.execute {
            try {
                val h = DeviceHealth.collect(this)
                runOnUiThread {
                    if (isDestroyed) return@runOnUiThread
                    val level = h.optInt("batteryLevel", -1)
                    val charging = h.optBoolean("isCharging")
                    batteryText.text = if (level >= 0) "$level%" + (if (charging) " · Charging" else "") else "Battery —"
                    stats["battery"]?.set(if (level >= 0) "$level%" else "—", if (charging) "Charging" else "Battery", level)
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

    private fun listenerEnabled(): Boolean = try {
        val c = android.content.ComponentName(this, PearNotificationListener::class.java)
        if (Build.VERSION.SDK_INT >= 27)
            getSystemService(android.app.NotificationManager::class.java).isNotificationListenerAccessGranted(c)
        else Settings.Secure.getString(contentResolver, "enabled_notification_listeners")?.contains(c.flattenToString()) == true
    } catch (_: Exception) { false }

    // ------------------------------------------------------------------ actions

    private fun setRunning(on: Boolean) {
        if (!on && engine.isRunning) {
            CompanionKeepAliveService.stop(this)
            engine.stopCompanion()
            toast("PearConnect paused")
        } else if (on && !engine.isRunning) {
            CompanionKeepAliveService.start(this)
            toast("PearConnect is on")
        }
        handler.postDelayed({ refresh() }, 300)
    }

    private val offlineReason get() = when {
        !engine.isRunning -> "PearConnect is paused. Turn it on first."
        engine.pairedDesktops().isEmpty() -> "No desktop paired yet. Tap Pair to scan your desktop's QR code."
        else -> "Desktop is offline. Open PearConnect on it, or join the same Wi-Fi / turn on Bluetooth."
    }

    private fun pingDesktop() {
        engine.pingAll()
        toast("Ping sent to your desktop")
    }

    private fun sendClipboard() {
        val clip = getSystemService(android.content.ClipboardManager::class.java).primaryClip
        val text = clip?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.coerceToText(this)?.toString().orEmpty()
        if (text.isBlank()) { toast("Clipboard is empty. Copy something first."); return }
        engine.sendClipboard(text)
        toast("Sent to your desktop's clipboard")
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

    private fun requestBatteryExemption() {
        try {
            startActivity(Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, Uri.parse("package:$packageName")))
        } catch (_: Exception) { startActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS)) }
    }

    private fun requestDeviceAdmin() {
        startActivity(Intent(android.app.admin.DevicePolicyManager.ACTION_ADD_DEVICE_ADMIN)
            .putExtra(android.app.admin.DevicePolicyManager.EXTRA_DEVICE_ADMIN, PhoneActions.adminComponent(this))
            .putExtra(android.app.admin.DevicePolicyManager.EXTRA_ADD_EXPLANATION,
                "Lets the Lock button in PearConnect on your desktop lock this phone's screen."))
    }

    private fun openAccessibilitySettings() {
        startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS))
        toast("Open PearConnect (may be under Installed apps) and turn it on. If it's greyed out: App info → ⋮ → Allow restricted settings.", long = true)
    }

    private fun openListenerSettings() {
        val component = android.content.ComponentName(this, PearNotificationListener::class.java)
        val detail = Intent(Settings.ACTION_NOTIFICATION_LISTENER_DETAIL_SETTINGS)
            .putExtra(Settings.EXTRA_NOTIFICATION_LISTENER_COMPONENT_NAME, component.flattenToString())
        try { startActivity(detail) } catch (_: Exception) { startActivity(Intent(Settings.ACTION_NOTIFICATION_LISTENER_SETTINGS)) }
        toast("Turn on PearConnect. If it's greyed out: App info → ⋮ → Allow restricted settings.", long = true)
    }

    @Deprecated("ZXing capture activity returns through onActivityResult")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        try {
            if (requestCode == REQUEST_PICK) {
                val uri = data?.data
                if (resultCode == RESULT_OK && uri != null) {
                    engine.sendUri(uri)
                    toast("Sending to your desktop…")
                }
                return
            }
            val result = IntentIntegrator.parseActivityResult(requestCode, resultCode, data)
            if (result != null) {
                val contents = result.contents ?: return
                val qr = PairQr.parse(contents)
                if (qr == null) {
                    engine.note("That QR code is not a valid PearConnect pairing code")
                    toast("That isn't a PearConnect pairing code. Scan the one on your desktop.")
                } else {
                    engine.pairFromQr(qr)
                    toast("Pairing with your desktop…")
                }
                return
            }
        } catch (e: Exception) {
            toast("Couldn't finish that: ${e.message ?: e.javaClass.simpleName}", long = true)
            return
        }
        super.onActivityResult(requestCode, resultCode, data)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        if (intent.action == Intent.ACTION_SEND) safe("Sharing") { engine.handleShareIntent(intent); toast("Sending to your desktop…") }
    }

    @Deprecated("Legacy Activity permission callback")
    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<out String>, grantResults: IntArray) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        try {
            engine.onPermissionResult(requestCode, grantResults)
            if (requestCode == REQUEST_SMS || requestCode == REQUEST_CALLS) {
                engine.permissionsChanged()
                if (requestCode == REQUEST_SMS && engine.sms.canRead())
                    Thread { try { engine.sms.sendConversations() } catch (_: Exception) {} }.start()
                if (grantResults.isNotEmpty() && grantResults.all { it == PackageManager.PERMISSION_GRANTED })
                    toast(if (requestCode == REQUEST_SMS) "Messages turned on" else "Calls turned on")
                else toast("Not allowed. If Android blocked it: App info → ⋮ → Allow restricted settings, then try again.", long = true)
            }
        } catch (e: Exception) {
            toast("Couldn't apply permission: ${e.message ?: e.javaClass.simpleName}")
        }
        refresh()
    }

    override fun onDestroy() {
        if (engine.ui === this) engine.ui = null
        handler.removeCallbacksAndMessages(null)
        workers.shutdownNow()
        super.onDestroy()
    }

    /** Runs [block]; on failure shows a toast with the reason instead of crashing. */
    private inline fun safe(what: String?, block: () -> Unit) {
        try { block() } catch (e: Exception) {
            android.util.Log.w("PearConnect", "$what failed", e)
            if (what != null) toast(when (e) {
                is android.content.ActivityNotFoundException -> "$what: this phone has no app for that"
                is SecurityException -> "$what: Android didn't allow it"
                else -> "$what didn't work: ${e.message ?: e.javaClass.simpleName}"
            }, long = true)
        }
    }

    private fun toast(msg: String, long: Boolean = false) {
        if (isFinishing || isDestroyed) return
        Toast.makeText(this, msg, if (long) Toast.LENGTH_LONG else Toast.LENGTH_SHORT).show()
    }

    // ------------------------------------------------------------------ components

    private inner class PermRow(val check: () -> Boolean, val slot: FrameLayout, val enable: () -> Unit, val title: String) {
        fun update() {
            val on = try { check() } catch (_: Exception) { false }
            slot.removeAllViews()
            slot.addView(if (on) text("On", 14f, tGreen, bold = true).apply { setPadding(dp(8), 0, dp(2), 0) }
            else text("Turn on", 14f, 0xffffffff.toInt(), bold = true).apply {
                setPadding(dp(14), dp(7), dp(14), dp(7))
                background = ripple(rounded(cAccent, 16f), 16f)
                setOnClickListener { safe(title) { enable() } }
            })
        }
    }

    private fun permRow(icon: Int, color: Int, title: String, sub: String, check: () -> Boolean, enable: () -> Unit): View {
        val slot = FrameLayout(this)
        permRows += PermRow(check, slot, enable, title).also { it.update() }
        return row(icon, color, title, sub, slot)
    }

    private fun mediaRow(key: String, icon: Int, color: Int, title: String, sub: String): View {
        val sw = Switch(this).apply {
            setOnCheckedChangeListener { _, on ->
                if (syncingSwitches) return@setOnCheckedChangeListener
                safe(title) {
                    MediaPrefs.set(this@MainActivity, key, on)
                    engine.mediaPrefsChanged()
                    toast("$title ${if (on) "shared with" else "no longer shared with"} your desktop")
                }
            }
        }
        mediaSwitches[key] = sw
        return row(icon, color, title, sub, sw)
    }

    /** Android's sensor-privacy switches, flipped through Quick Settings tiles. */
    private fun sensorRows(): List<View> {
        val sensorPrefs = getSharedPreferences("identity", MODE_PRIVATE)
        return listOf(
            Triple("sensors_off", "Sensors Off", "Needs Developer options → Quick settings developer tiles → Sensors Off"),
            Triple("camera_access", "Camera access", if (Build.VERSION.SDK_INT >= 31) "Allow apps to use the camera" else "Needs Android 12 or later"),
            Triple("mic_access", "Microphone access", if (Build.VERSION.SDK_INT >= 31) "Allow apps to use the microphone" else "Needs Android 12 or later"),
        ).map { (key, title, sub) ->
            val sw = Switch(this)
            sw.isChecked = sensorPrefs.getBoolean("sensor.$key", key != "sensors_off")
            sw.isEnabled = key == "sensors_off" || Build.VERSION.SDK_INT >= 31
            var reverting = false
            sw.setOnCheckedChangeListener { _, on ->
                if (reverting) return@setOnCheckedChangeListener
                val revert = { reason: String ->
                    reverting = true; sw.isChecked = !on; reverting = false
                    toast(reason, long = true)
                }
                try {
                    PhoneControls.handle(this, "this phone", org.json.JSONObject().put("toggle", key).put("enable", on)) { r ->
                        runOnUiThread {
                            if (r.optBoolean("ok")) {
                                sensorPrefs.edit().putBoolean("sensor.$key", on).apply()
                                toast("$title ${if (on) "on" else "off"}")
                            } else revert(r.optString("error").ifBlank { "Couldn't change $title. Turn on Remote control above." })
                        }
                    }
                } catch (e: Exception) { revert("Couldn't change $title: ${e.message ?: e.javaClass.simpleName}") }
            }
            val icon = when (key) { "camera_access" -> R.drawable.ic_videocam; "mic_access" -> R.drawable.ic_mic; else -> R.drawable.ic_sensors_off }
            row(icon, tGrey, title, sub, sw)
        }
    }

    /** Row with a chevron; when [needsLink] it explains why instead of acting while offline. */
    private fun navRow(icon: Int, color: Int, title: String, sub: String, needsLink: Boolean = false,
                       chevron: Boolean = true, onClick: (() -> Unit)?): View {
        val trailing = if (chevron && onClick != null) ImageView(this).apply {
            setImageResource(R.drawable.ic_chevron); imageTintList = ColorStateList.valueOf(cSub)
            layoutParams = LinearLayout.LayoutParams(dp(22), dp(22))
        } else null
        return row(icon, color, title, sub, trailing).apply {
            if (onClick != null) {
                background = ripple(null, 16f)
                setOnClickListener {
                    if (needsLink && !connected) toast(offlineReason, long = true)
                    else safe(title) { onClick() }
                }
            }
        }
    }

    private fun row(icon: Int, color: Int, title: String, sub: String, trailing: View?): LinearLayout =
        LinearLayout(this).apply {
            gravity = Gravity.CENTER_VERTICAL
            minimumHeight = dp(60)
            setPadding(dp(14), dp(10), dp(14), dp(10))
            addView(iconTile(icon, color), LinearLayout.LayoutParams(dp(36), dp(36)).apply { marginEnd = dp(12) })
            addView(LinearLayout(context).apply {
                orientation = LinearLayout.VERTICAL
                addView(text(title, 16f, cText).apply { maxLines = 1; ellipsize = android.text.TextUtils.TruncateAt.END })
                if (sub.isNotEmpty()) addView(text(sub, 13f, cSub))
            }, LinearLayout.LayoutParams(0, -2, 1f))
            if (trailing != null) addView(trailing, (trailing.layoutParams as? LinearLayout.LayoutParams
                ?: LinearLayout.LayoutParams(-2, -2)).apply { marginStart = dp(8) })
        }

    /** Coloured 36 dp rounded-square tile with a white glyph (spec: radius 9). */
    private fun iconTile(icon: Int, color: Int) = FrameLayout(this).apply {
        background = rounded(color, 9f)
        addView(ImageView(context).apply {
            setImageResource(icon)
            imageTintList = ColorStateList.valueOf(0xffffffff.toInt())
        }, FrameLayout.LayoutParams(dp(21), dp(21), Gravity.CENTER))
    }

    private fun card() = LinearLayout(this).apply {
        orientation = LinearLayout.VERTICAL
        background = rounded(cCard, 16f, stroke = cLine)
        clipToOutline = true
    }

    /** Adds [v] to a grouped card, with an inset hairline between rows. */
    private fun addRow(card: LinearLayout, v: View) {
        if (card.childCount > 0) card.addView(View(this).apply { setBackgroundColor(cLine) },
            LinearLayout.LayoutParams(-1, 1).apply { marginStart = dp(62) })
        card.addView(v)
    }

    private fun emptyState(icon: Int, line: String): View = LinearLayout(this).apply {
        orientation = LinearLayout.VERTICAL
        gravity = Gravity.CENTER_HORIZONTAL
        setPadding(dp(20), dp(20), dp(20), dp(20))
        addView(ImageView(context).apply {
            setImageResource(icon); imageTintList = ColorStateList.valueOf(cSub); alpha = 0.7f
        }, LinearLayout.LayoutParams(dp(36), dp(36)).apply { bottomMargin = dp(8) })
        addView(text(line, 14f, cSub).apply { gravity = Gravity.CENTER })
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
            background = rounded(cCard, 16f, stroke = cLine)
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

    private fun actionTile(icon: Int, label: String, color: Int, needsLink: Boolean, onClick: () -> Unit): View =
        LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER
            setPadding(dp(4), dp(14), dp(4), dp(12))
            background = ripple(rounded(cCard, 16f, stroke = cLine), 16f)
            isClickable = true
            contentDescription = label
            setOnClickListener {
                if (needsLink && !connected) toast(offlineReason, long = true)
                else safe(label) { onClick() }
            }
            addView(FrameLayout(context).apply {
                background = rounded(color, 12f)
                addView(ImageView(context).apply {
                    setImageResource(icon)
                    imageTintList = ColorStateList.valueOf(0xffffffff.toInt())
                }, FrameLayout.LayoutParams(dp(22), dp(22), Gravity.CENTER))
            }, LinearLayout.LayoutParams(dp(44), dp(44)).apply { bottomMargin = dp(8) })
            addView(text(label, 13f, cText).apply { gravity = Gravity.CENTER; maxLines = 1 })
        }

    private fun tip(icon: Int, tint: Int, title: String, body: String, action: String, onClick: () -> Unit): View =
        LinearLayout(this).apply {
            setPadding(dp(14), dp(14), dp(14), dp(12))
            background = rounded(cCard, 16f, stroke = cLine)
            addView(iconTile(icon, tint), LinearLayout.LayoutParams(dp(36), dp(36)).apply { marginEnd = dp(12) })
            addView(LinearLayout(context).apply {
                orientation = LinearLayout.VERTICAL
                addView(text(title, 15f, cText, bold = true))
                addView(text(body, 13f, cSub).apply { setPadding(0, dp(2), 0, dp(6)); setLineSpacing(0f, 1.1f) })
                addView(text(action, 14f, cAccent, bold = true).apply {
                    setPadding(0, dp(4), 0, dp(2))
                    setOnClickListener { safe(title) { onClick() } }
                })
            }, LinearLayout.LayoutParams(0, -2, 1f))
        }

    /** Text field saved to SharedPreferences as you type. */
    private fun prefField(label: String, key: String, password: Boolean): View = android.widget.EditText(this).apply {
        hint = label
        textSize = 15f
        setTextColor(cText)
        setHintTextColor(cSub)
        isSingleLine = true
        background = rounded(cMuted, 10f)
        setPadding(dp(12), dp(10), dp(12), dp(10))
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

    private fun sectionLabel(t: String) = text(t, 22f, cText, bold = true).apply { setPadding(dp(4), 0, 0, 0) }
    private fun caption(t: String) = text(t.uppercase(), 12f, cSub).apply { setPadding(dp(16), 0, 0, 0); letterSpacing = 0.04f }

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
        ColorStateList.valueOf(if (dark) 0x33ffffff else 0x1f000000),
        content, rounded(0xffffffff.toInt(), radiusDp)
    )

    private fun params(bottom: Int = 0, top: Int = 0) = LinearLayout.LayoutParams(-1, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
        bottomMargin = dp(bottom); topMargin = dp(top)
    }

    private fun dp(v: Int) = (v * resources.displayMetrics.density).toInt()
    private fun dpf(v: Float) = v * resources.displayMetrics.density

    companion object {
        private const val REQUEST_PICK = 210
        private const val REQUEST_SMS = 211
        private const val REQUEST_CALLS = 212
    }
}

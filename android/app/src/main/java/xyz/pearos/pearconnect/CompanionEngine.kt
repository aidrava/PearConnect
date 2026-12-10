package xyz.pearos.pearconnect

import android.app.Activity
import android.app.AlertDialog
import android.Manifest
import android.content.Context
import android.content.Intent
import android.bluetooth.BluetoothManager
import android.bluetooth.BluetoothSocket
import android.graphics.drawable.GradientDrawable
import android.net.wifi.WifiManager
import android.os.Bundle
import android.net.Uri
import android.provider.OpenableColumns
import android.widget.Button
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import com.google.zxing.integration.android.IntentIntegrator
import org.json.JSONObject
import java.io.BufferedInputStream
import java.io.BufferedOutputStream
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.io.InputStream
import java.io.OutputStream
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.ServerSocket
import java.net.Socket
import java.security.MessageDigest
import java.util.UUID
import java.nio.ByteBuffer
import java.util.concurrent.Executors
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import javax.net.ssl.SSLContext
import javax.net.ssl.SSLSocket
import javax.net.ssl.SSLEngine
import javax.net.ssl.SSLEngineResult
import javax.net.ssl.X509TrustManager
import java.security.cert.X509Certificate
import java.util.concurrent.ConcurrentHashMap

/** Initial LAN companion. Keep the service in foreground while the activity is open. */
/** All PearConnect networking. Lives in CompanionKeepAliveService so auto-connect runs without the UI. */
class CompanionEngine(base: Context) : android.content.ContextWrapper(base) {
    @Volatile var ui: MainActivity? = null
    private val main = android.os.Handler(android.os.Looper.getMainLooper())
    private fun runOnUiThread(r: () -> Unit) { main.post(r) }
    @Volatile var statusText = "Not advertising"; private set
    val logText = StringBuilder()
    private fun setStatus(t: String) { statusText = t; main.post { ui?.refresh() } }

    /** deviceId -> (name, set of live transports "wifi" | "bluetooth"). Read by the UI. */
    data class Link(val name: String, val transports: Set<String>)
    val links = ConcurrentHashMap<String, Link>()
    @Volatile var bluetoothReady = false; private set
    val isRunning get() = running.get()
    private fun linkUp(id: String, name: String, t: String) {
        val first = links[id] == null
        links.compute(id) { _, old -> Link(name, (old?.transports ?: emptySet()) + t) }
        main.post { ui?.refresh() }
        // A desktop just appeared: give it the current notifications (silently) and any live call.
        if (first) workers.execute {
            Thread.sleep(800)
            PearNotificationListener.instance?.sendAllActive()
            callMonitor.resendIfActive()
            sendCapabilities()
        }
    }

    /** Send a packet to every connected desktop, once each (Wi-Fi preferred, else Bluetooth). */
    fun broadcast(type: String, body: JSONObject) {
        workers.execute {
            for (id in links.keys) {
                val out: OutputStream = peerOutputs[id] ?: btOutputs[id] ?: continue
                try { send(out, type, body) } catch (_: Exception) {}
            }
        }
    }

    val sms by lazy { SmsBridge(this) { type, body -> broadcast(type, body) } }
    val callLog by lazy { CallLogBridge(this) { type, body -> broadcast(type, body) } }
    val callMonitor by lazy { CallMonitor(this) { type, body -> broadcast(type, body) } }
    private fun linkDown(id: String, t: String) {
        links.computeIfPresent(id) { _, old -> (old.transports - t).let { if (it.isEmpty()) null else old.copy(transports = it) } }
        if (links.isEmpty() && running.get()) statusText = "Waiting for your desktop"
        main.post { ui?.refresh() }
    }
    fun pairedDesktops(): Map<String, String> = prefs().all.keys.filter { it.startsWith("fp:") }
        .associate { k -> k.removePrefix("fp:") to (prefs().getString("name:${k.removePrefix("fp:")}", null) ?: "Desktop") }
    fun forget(peerId: String) {
        prefs().edit().remove("fp:$peerId").remove("name:$peerId").remove("host:$peerId").remove("paired:$peerId").apply()
        main.post { ui?.refresh() }
    }
    fun pingAll() {
        workers.execute {
            peerOutputs.values.forEach { try { send(it, "kdeconnect.ping", JSONObject().put("message", "Hello from $deviceName")) } catch (_: Exception) {} }
            btOutputs.values.forEach { try { send(it, "kdeconnect.ping", JSONObject().put("message", "Hello from $deviceName")) } catch (_: Exception) {} }
        }
        note(if (peerOutputs.isEmpty() && btOutputs.isEmpty()) "No desktop connected to ping" else "Pinged your desktop")
    }
    private val btOutputs = ConcurrentHashMap<String, OutputStream>()
    private var started = false
    private val workers = Executors.newCachedThreadPool()
    private val running = AtomicBoolean(false)
    private val announceNow = java.util.concurrent.Semaphore(0)
    private var netCallback: android.net.ConnectivityManager.NetworkCallback? = null
    private val btStateReceiver = object : android.content.BroadcastReceiver() {
        override fun onReceive(c: Context, i: Intent) {
            when (i.getIntExtra(android.bluetooth.BluetoothAdapter.EXTRA_STATE, -1)) {
                android.bluetooth.BluetoothAdapter.STATE_ON -> ensureBluetoothListener()
                android.bluetooth.BluetoothAdapter.STATE_TURNING_OFF, android.bluetooth.BluetoothAdapter.STATE_OFF -> {
                    try { btListener?.close() } catch (_: Exception) {}
                    bluetoothReady = false; main.post { ui?.refresh() }
                }
            }
        }
    }
    private var multicastLock: WifiManager.MulticastLock? = null
    @Volatile private var listener: ServerSocket? = null
    @Volatile private var btListener: android.bluetooth.BluetoothServerSocket? = null
    @Volatile private var expectedQrPeerId: String = ""
    private val peers = linkedMapOf<String, String>()
    private val peerPearConnect = ConcurrentHashMap<String, Boolean>()
    private val peerOutputs = ConcurrentHashMap<String, BufferedOutputStream>()
    private val peerAddresses = ConcurrentHashMap<String, String>()
    private val mediaStreamer by lazy { AndroidMediaStreamer(this, deviceId) { note(it) } }
    private val caps = listOf(
        "kdeconnect.pair", "kdeconnect.ping", "kdeconnect.battery",
        "kdeconnect.connectivity_report", "kdeconnect.share.request",
        "kdeconnect.notification", "kdeconnect.notification.reply", "kdeconnect.notification.action",
        "kdeconnect.notification.request", "pearconnect.notification.open", "kdeconnect.sms.messages", "kdeconnect.sms.request",
        "kdeconnect.sms.request_conversations", "kdeconnect.sms.request_conversation",
        "kdeconnect.telephony", "kdeconnect.telephony.request_mute", "pearconnect.calllog", "pearconnect.calllog.request",
        "pearconnect.identity", "pearconnect.health", "pearconnect.health.request",
        "pearconnect.airdrop.offer", "pearconnect.airdrop.response",
        "pearconnect.filesync.manifest", "pearconnect.filesync.get", "pearconnect.filesync.put",
        "pearconnect.wifi.hotspot", "pearconnect.phone.toggle", "pearconnect.phone.capabilities",
        "pearconnect.media.config", "pearconnect.phone_audio.control", "pearconnect.phone_audio.audio"
    )

    private val deviceId: String by lazy {
        getSharedPreferences("identity", MODE_PRIVATE).let { prefs ->
            prefs.getString("deviceId", null) ?: UUID.randomUUID().toString().also {
                prefs.edit().putString("deviceId", it).apply()
            }
        }
    }
    private val deviceName: String by lazy {
        "${android.os.Build.MANUFACTURER} ${android.os.Build.MODEL}".trim()
    }

    /** Idempotent: start all transports and watch network / Bluetooth changes. */
    @Synchronized fun start() {
        startCompanion()
        if (started) return
        started = true
        registerReceiver(btStateReceiver, android.content.IntentFilter(android.bluetooth.BluetoothAdapter.ACTION_STATE_CHANGED))
        sms.start()
        callMonitor.start()
        callLog.start()
        PhoneActions.watchTether(this)
        PhoneAudio.onStopped = { mediaStreamer.stopPhoneAudio(); note("Phone sound sharing ended") }
        val cm = getSystemService(Context.CONNECTIVITY_SERVICE) as android.net.ConnectivityManager
        netCallback = object : android.net.ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: android.net.Network) { announceNow.release() }
            override fun onLinkPropertiesChanged(network: android.net.Network, lp: android.net.LinkProperties) { announceNow.release() }
        }.also { cm.registerNetworkCallback(android.net.NetworkRequest.Builder().build(), it) }
    }

    @Synchronized fun shutdown() {
        if (!started) return
        started = false
        try { unregisterReceiver(btStateReceiver) } catch (_: Exception) {}
        netCallback?.let { (getSystemService(Context.CONNECTIVITY_SERVICE) as android.net.ConnectivityManager).unregisterNetworkCallback(it) }
        sms.stop()
        callMonitor.stop()
        callLog.stop()
        stopCompanion()
    }

    /** Re-hook SMS / call monitoring after the user grants permissions in the app. */
    fun permissionsChanged() { sms.start(); callMonitor.start(); callLog.start() }


    private fun prefs() = getSharedPreferences("identity", MODE_PRIVATE)

    private fun rememberHost(peerId: String, host: String) {
        if (host.isNotBlank() && host != "127.0.0.1") prefs().edit().putString("host:$peerId", host).apply()
    }

    /** Every place a desktop could hear us: global + per-interface broadcast (Wi-Fi, hotspot, USB/BT tether) and last-known hosts. */
    private fun announceTargets(): Set<java.net.InetAddress> {
        val out = linkedSetOf<java.net.InetAddress>(java.net.InetAddress.getByName("255.255.255.255"))
        try {
            for (ni in java.net.NetworkInterface.getNetworkInterfaces()) {
                if (!ni.isUp || ni.isLoopback) continue
                ni.interfaceAddresses.mapNotNullTo(out) { it.broadcast }
            }
        } catch (_: Exception) {}
        prefs().all.forEach { (k, v) ->
            if (k.startsWith("host:") && v is String) try { out += java.net.InetAddress.getByName(v) } catch (_: Exception) {}
        }
        return out
    }

    fun pairFromQr(qr: PairQr) {
        expectedQrPeerId = qr.deviceId
        rememberHost(qr.deviceId, qr.host)
        note("Pairing with ${qr.name.ifBlank { qr.deviceId }} at ${qr.host}:${qr.port}…")
        setStatus("Connecting to ${qr.name.ifBlank { "desktop" }}…")
        startCompanion()
        workers.execute {
            repeat(50) { if (listener != null || !running.get()) return@repeat; Thread.sleep(100) }
            if (!running.get() || listener == null) { note("Could not start the local listener for QR pairing"); return@execute }
            try {
                val bytes = (identity().toString() + "\n").toByteArray(Charsets.UTF_8)
                DatagramSocket().use { socket ->
                    socket.send(DatagramPacket(bytes, bytes.size,
                        java.net.InetAddress.getByName(qr.host), qr.port))
                }
                note("Sent pairing discovery to the scanned desktop; TLS starts when it connects")
            } catch (e: Exception) {
                expectedQrPeerId = ""
                note("QR pairing failed: ${e.message}")
            }
        }
    }

    private fun identity(): JSONObject = JSONObject()
        .put("id", System.currentTimeMillis())
        .put("type", "kdeconnect.identity")
        .put("body", JSONObject()
            .put("deviceId", deviceId)
            .put("deviceName", deviceName)
            .put("deviceType", "phone")
            .put("protocolVersion", 8)
            .put("tcpPort", PORT)
            .put("incomingCapabilities", org.json.JSONArray(caps))
            .put("outgoingCapabilities", org.json.JSONArray(caps))
            .put("pearConnect", true)
            .put("pearConnectVersion", "0.1.0")
            .put("model", android.os.Build.MODEL)
            .put("osVersion", android.os.Build.VERSION.RELEASE))

    fun startCompanion() {
        if (!running.compareAndSet(false, true)) {
            if (!hasBluetoothRuntimePermissions()) requestBluetoothPermissions()
            return
        }
        val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
        multicastLock = wifi.createMulticastLock("pearconnect-discovery").apply {
            setReferenceCounted(false); acquire()
        }
        setStatus("Advertising on Wi-Fi · $deviceName")
        note("Advertising identity $deviceId on UDP $PORT")
        workers.execute { runTcpListener() }
        workers.execute { runBroadcaster() }
        if (hasBluetoothRuntimePermissions()) ensureBluetoothListener()
        else requestBluetoothPermissions()
    }

    private val btLoopActive = AtomicBoolean(false)
    /** Start the RFCOMM accept loop once; it re-registers itself if the socket dies. */
    fun ensureBluetoothListener() {
        if (!running.get() || !hasBluetoothRuntimePermissions()) return
        if (btLoopActive.compareAndSet(false, true)) workers.execute {
            try {
                var backoff = 2000L
                while (running.get()) {
                    val adapter = (getSystemService(Context.BLUETOOTH_SERVICE) as BluetoothManager).adapter
                    if (adapter == null || !adapter.isEnabled) break  // btStateReceiver restarts us on STATE_ON
                    val accepted = runBluetoothListener()
                    if (!running.get()) break
                    Thread.sleep(if (accepted) 500 else backoff)
                    backoff = if (accepted) 2000L else minOf(backoff * 2, 30_000L)
                }
            } catch (_: InterruptedException) {
            } finally { btLoopActive.set(false); bluetoothReady = false; main.post { ui?.refresh() } }
        }
    }

    fun onPermissionResult(requestCode: Int, grantResults: IntArray) {
        if (requestCode == REQUEST_BT_PERMS && grantResults.isNotEmpty() &&
            grantResults.all { it == android.content.pm.PackageManager.PERMISSION_GRANTED }) {
            ensureBluetoothListener()
        } else if (requestCode == REQUEST_BT_PERMS) note("Bluetooth permission declined; LAN pairing remains active.")
        if (requestCode == REQUEST_CAMERA || requestCode == REQUEST_MIC) {
            val retry = pendingMedia
            pendingMedia = null
            if (grantResults.firstOrNull() == android.content.pm.PackageManager.PERMISSION_GRANTED) retry?.invoke()
            else note("Media permission denied")
        }
    }

    fun hasBluetoothRuntimePermissions(): Boolean = android.os.Build.VERSION.SDK_INT < 31 ||
        (checkSelfPermission(Manifest.permission.BLUETOOTH_CONNECT) == android.content.pm.PackageManager.PERMISSION_GRANTED &&
         checkSelfPermission(Manifest.permission.BLUETOOTH_ADVERTISE) == android.content.pm.PackageManager.PERMISSION_GRANTED &&
         checkSelfPermission(Manifest.permission.BLUETOOTH_SCAN) == android.content.pm.PackageManager.PERMISSION_GRANTED)

    private fun requestBluetoothPermissions() {
        val ui = ui ?: run { note("Open PearConnect to grant Bluetooth permission"); return }
        if (android.os.Build.VERSION.SDK_INT >= 31) ui.requestPermissions(arrayOf(
            Manifest.permission.BLUETOOTH_CONNECT,
            Manifest.permission.BLUETOOTH_ADVERTISE,
            Manifest.permission.BLUETOOTH_SCAN,
        ), REQUEST_BT_PERMS)
    }

    fun stopCompanion() {
        running.set(false)
        try { listener?.close() } catch (_: Exception) { }
        listener = null
        try { btListener?.close() } catch (_: Exception) { }
        btListener = null
        multicastLock?.let { if (it.isHeld) it.release() }
        multicastLock = null
        bluetoothReady = false
        setStatus("Paused")
        note("Stopped")
    }

    private fun runBroadcaster() {
        while (running.get()) {
            try {
                val bytes = identity().toString().plus("\n").toByteArray(Charsets.UTF_8)
                DatagramSocket().use { s ->
                    s.broadcast = true
                    for (target in announceTargets()) try {
                        s.send(DatagramPacket(bytes, bytes.size, target, PORT))
                    } catch (_: Exception) {}
                }
            } catch (e: Exception) { note("Discovery: ${e.message}") }
            try { announceNow.tryAcquire(5, TimeUnit.SECONDS); announceNow.drainPermits() } catch (_: InterruptedException) { return }
        }
    }

    private fun runTcpListener() {
        try {
            ServerSocket(PORT).use { server ->
                listener = server
                server.reuseAddress = true
                while (running.get()) {
                    try {
                        val socket = server.accept()
                        workers.execute { handlePeer(socket) }
                    } catch (e: Exception) { if (running.get()) note("Listener: ${e.message}") }
                }
            }
        } catch (e: Exception) { note("Cannot listen on TCP $PORT: ${e.message}") }
        finally { listener = null }
    }

    /** One RFCOMM server lifetime. Returns true if it accepted at least one peer. */
    @Suppress("MissingPermission")
    private fun runBluetoothListener(): Boolean {
        var accepted = false
        try {
            val adapter = (getSystemService(Context.BLUETOOTH_SERVICE) as BluetoothManager).adapter ?: return false
            // Insecure: works with any bonded desktop even if link keys were refreshed; TLS pinning secures the channel.
            adapter.listenUsingInsecureRfcommWithServiceRecord("PearConnect", BT_UUID).use { server ->
                btListener = server
                bluetoothReady = true
                main.post { ui?.refresh() }
                android.util.Log.i("PearConnect", "Bluetooth service ready")
                while (running.get()) {
                    val socket = server.accept()  // throws when closed or Bluetooth turns off
                    accepted = true
                    workers.execute { handleBluetoothPeer(socket) }
                }
            }
        } catch (e: SecurityException) { note("Bluetooth permission required") }
        catch (e: Exception) { if (running.get()) android.util.Log.w("PearConnect", "Bluetooth listener: ${e.message}") }
        finally { btListener = null; bluetoothReady = false }
        return accepted
    }

    private fun handlePeer(raw: Socket) {
        raw.use { socket ->
            socket.soTimeout = 10000
            val plainIn = BufferedInputStream(socket.getInputStream())
            val plainOut = BufferedOutputStream(socket.getOutputStream())
            // Initiator sends identity first; answer once the peer's plain identity arrives.
            val desktopLine = readLine(plainIn) ?: return
            val desktop = JSONObject(desktopLine)
            if (desktop.optString("type") != "kdeconnect.identity") return
            val body = desktop.optJSONObject("body") ?: return
            val peerId = body.optString("deviceId")
            if (peerId.isBlank()) return
            val expectedId = expectedQrPeerId
            if (expectedId.isNotBlank() && expectedId != peerId) {
                note("Ignored ${body.optString("deviceName", peerId)}; QR selected a different desktop")
                return
            }
            val peerName = body.optString("deviceName", peerId)
            peerPearConnect[peerId] = body.optBoolean("pearConnect", false)
            plainOut.write((identity().toString() + "\n").toByteArray(Charsets.UTF_8)); plainOut.flush()
            note("Found $peerName at ${socket.inetAddress.hostAddress}; upgrading to TLS")
            try {
                val tls = sslContext().socketFactory.createSocket(
                    socket, socket.inetAddress.hostAddress, socket.port, false
                ) as SSLSocket
                tls.use { secure ->
                    secure.useClientMode = true
                    // This is the long-lived companion/control channel. A read timeout here
                    // tears down idle camera/mic sessions and forces needless USB reconnects.
                    secure.soTimeout = 0
                    secure.startHandshake()
                    val fingerprint = fingerprint(secure)
                    val known = getSharedPreferences("identity", MODE_PRIVATE).getString("fp:$peerId", null)
                    if (known != null && known != fingerprint) {
                        note("Rejected $peerName: certificate changed")
                        return
                    }
                    if (known == null) {
                        if (!confirmFirstTrust(peerName, fingerprint)) {
                            note("Pairing declined for $peerName")
                            return
                        }
                        getSharedPreferences("identity", MODE_PRIVATE).edit().putString("fp:$peerId", fingerprint).apply()
                    }
                    peers[peerId] = peerName
                    prefs().edit().putString("name:$peerId", peerName).apply()
                    // adb forwards a USB link to the phone's loopback; everything else is the network.
                    val tcpKind = if (socket.inetAddress.isLoopbackAddress) "usb" else "wifi"
                    linkUp(peerId, peerName, tcpKind)
                    setStatus("Connected to $peerName")
                    note("TLS connected · SHA-256 ${fingerprint.take(16)}…")
                    val input = BufferedInputStream(secure.inputStream)
                    val output = BufferedOutputStream(secure.outputStream)
                    peerOutputs[peerId] = output
                    peerAddresses[peerId] = socket.inetAddress.hostAddress ?: ""
                    rememberHost(peerId, socket.inetAddress.hostAddress ?: "")
                    send(output, "kdeconnect.pair", JSONObject().put("pair", true).put("autoPair", true))
                    if (expectedId == peerId) expectedQrPeerId = ""
                    send(output, "kdeconnect.ping", JSONObject().put("message", "PearConnect Android connected"))
                    while (running.get()) {
                        val line = readLine(input) ?: break
                        val packet = JSONObject(line)
                        val type = packet.optString("type")
                        val payload = packet.optJSONObject("body") ?: JSONObject()
                        dispatch(peerId, peerName, type, payload, output, socket.inetAddress.hostAddress ?: "127.0.0.1")
                    }
                    note("Disconnected from $peerName")
                }
            } catch (e: Exception) { note("Connection to $peerName failed: ${e.message}") }
            finally {
                if (peers.containsKey(peerId)) {
                    peers.remove(peerId)
                    peerOutputs.remove(peerId)
                    peerAddresses.remove(peerId)
                    linkDown(peerId, if (socket.inetAddress.isLoopbackAddress) "usb" else "wifi")
                }
            }
        }
    }

    @Suppress("MissingPermission")
    private fun handleBluetoothPeer(socket: BluetoothSocket) {
        var linkedId: String? = null
        socket.use { bt ->
            try {
                val plainIn = BufferedInputStream(bt.inputStream)
                val plainOut = BufferedOutputStream(bt.outputStream)
                val desktop = JSONObject(readLine(plainIn) ?: return)
                if (desktop.optString("type") != "kdeconnect.identity") return
                val body = desktop.optJSONObject("body") ?: return
                val id = body.optString("deviceId")
                if (id.isBlank()) return
                val peerName = body.optString("deviceName", id)
                peerPearConnect[id] = body.optBoolean("pearConnect", false)
                plainOut.write((identity().toString() + "\n").toByteArray(Charsets.UTF_8)); plainOut.flush()
                note("Bluetooth connection from $peerName; starting TLS")
                val tls = TlsEngineChannel(plainIn, plainOut, sslContext().createSSLEngine())
                tls.handshake()
                val fingerprint = fingerprint(tls.engine)
                val peerId = id
                val known = getSharedPreferences("identity", MODE_PRIVATE).getString("fp:$peerId", null)
                if (known != null && known != fingerprint) { note("Bluetooth peer certificate changed for $peerName"); return }
                if (known == null) {
                    if (!confirmFirstTrust(peerName, fingerprint)) { note("Bluetooth pairing declined"); return }
                    getSharedPreferences("identity", MODE_PRIVATE).edit().putString("fp:$peerId", fingerprint).apply()
                }
                linkedId = peerId
                peers[peerId] = peerName
                prefs().edit().putString("name:$peerId", peerName).apply()
                btOutputs[peerId] = tls.output
                linkUp(peerId, peerName, "bluetooth")
                setStatus("Connected to $peerName")
                note("Bluetooth TLS connected · SHA-256 ${fingerprint.take(16)}…")
                send(tls.output, "kdeconnect.pair", JSONObject().put("pair", true).put("autoPair", true))
                send(tls.output, "kdeconnect.ping", JSONObject().put("message", "PearConnect Android connected over Bluetooth"))
                while (running.get()) {
                    val line = tls.readLine() ?: break
                    val packet = JSONObject(line)
                    val type = packet.optString("type")
                    val payload = packet.optJSONObject("body") ?: JSONObject()
                    dispatch(peerId, peerName, type, payload, tls.output, null)
                }
                note("Bluetooth disconnected from $peerName")
            } catch (e: Exception) { note("Bluetooth session failed: ${e.message}") }
            finally {
                linkedId?.let { id ->
                    if (btOutputs.remove(id) != null) {
                        if (!peerOutputs.containsKey(id)) peers.remove(id)
                        linkDown(id, "bluetooth")
                    }
                }
            }
        }
    }

    private fun batteryPercent(): Int = try {
        val manager = getSystemService(Context.BATTERY_SERVICE) as android.os.BatteryManager
        manager.getIntProperty(android.os.BatteryManager.BATTERY_PROPERTY_CAPACITY)
    } catch (_: Exception) { -1 }

    /** Every desktop → phone packet, from any link. [host] is the desktop's IP, or null on Bluetooth. */
    private fun dispatch(peerId: String, peerName: String, type: String, payload: JSONObject, output: OutputStream, host: String?) {
        val trusted = prefs().getBoolean("paired:$peerId", false)
        when (type) {
            "kdeconnect.pair" -> {
                val accepted = payload.optBoolean("pair", false)
                prefs().edit().putBoolean("paired:$peerId", accepted).apply()
                note(if (accepted) "Paired with $peerName" else "Desktop ended pairing")
            }
            "pearconnect.airdrop.offer" -> pearDropReceiver(output).handleOffer(payload, peerName, host ?: "", trusted)
            "pearconnect.airdrop.chunk" -> pearDropReceiver(output).handleChunk(payload)
            "pearconnect.airdrop.response" -> note(
                if (payload.optBoolean("accepted", false)) "Desktop accepted the file" else "Desktop declined the file")
            "kdeconnect.share.request" -> if (peerPearConnect[peerId] != true) note("Legacy file sharing is not supported yet")
            "kdeconnect.ping" -> {
                note("Ping from $peerName: ${payload.optString("message", "Ping")}")
                send(output, "kdeconnect.ping", JSONObject().put("message", "Pong from $deviceName"))
            }
            "pearconnect.health.request" -> send(output, "pearconnect.health", DeviceHealth.collect(this))
            "pearconnect.camera.control" -> handleCameraControl(peerId, host, output, payload)
            "pearconnect.mic.control" -> handleMicControl(peerId, host, output, payload)
            "kdeconnect.findmyphone.request" -> PhoneActions.ring(this, peerName)
            "kdeconnect.lock.request" -> PhoneActions.lock(this, peerName)
            "kdeconnect.clipboard", "kdeconnect.clipboard.connect" -> payload.optString("content").takeIf { it.isNotEmpty() }?.let {
                PhoneActions.setClipboard(this, it); note("Clipboard received from $peerName")
            }
            "kdeconnect.notification.reply" -> PearNotificationListener.instance?.reply(
                payload.optString("requestReplyId"), payload.optString("message"))
                ?: note("Turn on notification access to reply from your desktop")
            "kdeconnect.notification.action" -> PearNotificationListener.instance?.invokeAction(
                payload.optString("key"), payload.optString("action"))
            "pearconnect.notification.open" -> if (payload.optBoolean("calls")) {
                try {
                    startActivity(Intent(Intent.ACTION_VIEW, android.provider.CallLog.Calls.CONTENT_URI)
                        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
                } catch (e: Exception) { note("Couldn't open the call log: ${e.message}") }
            } else PearNotificationListener.instance?.open(payload.optString("key"))
                ?: note("Turn on notification access so your desktop can open notifications")
            "pearconnect.notification.dismiss", "kdeconnect.notification.request" -> {
                val key = payload.optString("id").ifEmpty { payload.optString("cancel") }
                if (key.isNotEmpty()) PearNotificationListener.instance?.dismiss(key)
                else if (payload.optBoolean("request")) PearNotificationListener.instance?.sendAllActive()
            }
            "kdeconnect.sms.request_conversations" -> workers.execute { sms.sendConversations() }
            "kdeconnect.sms.request_conversation" -> workers.execute {
                sms.sendThread(payload.optString("threadID"), payload.optInt("numberToRequest", 200))
            }
            "kdeconnect.sms.request" -> if (payload.optBoolean("sendSms", true)) {
                val number = payload.optString("phoneNumber").ifEmpty {
                    payload.optJSONArray("addresses")?.optJSONObject(0)?.optString("address").orEmpty()
                }
                sms.send(number, payload.optString("messageBody"))
            }
            "kdeconnect.telephony.request_mute" -> callMonitor.silence()
            "pearconnect.calllog.request" -> workers.execute { callLog.send(payload.optLong("since", 0L)) }
            "pearconnect.telephony.decline" -> callMonitor.decline()
            "pearconnect.wifi.hotspot" -> if (!payload.has("state"))
                PhoneActions.hotspotRequest(this, peerName, payload.optString("action", "enable"))
            "pearconnect.phone.toggle" -> main.post {
                PhoneControls.handle(this, peerName, payload) { reply(output, "pearconnect.phone.toggle", it) }
            }
            "pearconnect.media.config" -> {
                MediaPrefs.update(this, payload)
                main.post { ui?.refresh() }
            }
            "pearconnect.phone_audio.control" -> handlePhoneAudioControl(peerId, peerName, host, output, payload)
            // Desktop bookkeeping this phone doesn't act on (yet): stay quiet instead of spamming the log.
            "pearconnect.identity", "pearconnect.network.mesh", "pearconnect.filesync.manifest" -> Unit
            else -> android.util.Log.d("PearConnect", "Unhandled packet $type")
        }
    }

    /** Sends media frames as packets on the control link — used when the desktop is only reachable over Bluetooth. */
    private inner class PacketFrameSink(private val out: OutputStream) : FrameSink {
        override val constrained = true
        override fun writeFrame(kind: Int, payload: ByteArray) {
            val data = android.util.Base64.encodeToString(payload, android.util.Base64.NO_WRAP)
            when (kind) {
                AndroidMediaStreamer.FRAME_VIDEO_JPEG ->
                    send(out, "pearconnect.camera.frame", JSONObject().put("codec", "jpeg").put("data", data))
                AndroidMediaStreamer.FRAME_PHONE_AUDIO_PCM -> send(out, "pearconnect.phone_audio.audio", JSONObject().put("data", data))
                else -> send(out, "pearconnect.mic.audio", JSONObject().put("data", data))
            }
        }
        override fun close() = Unit
    }

    /** Tell every desktop what this phone can do right now (accessibility on/off changes it). */
    fun sendCapabilities() = broadcast("pearconnect.phone.capabilities", PhoneControls.capabilities(this))

    /** Phone's own Media switches changed: let the desktop mirror them. */
    fun mediaPrefsChanged() {
        // Turning "Phone sound" off must end a running capture, not just the next one.
        if (!MediaPrefs.phoneAudio(this) && PhoneAudio.active) {
            mediaStreamer.stopPhoneAudio()
            PhoneAudio.release()
            note("Phone sound sharing stopped")
        }
        broadcast("pearconnect.media.config", MediaPrefs.toJson(this))
    }

    private fun reply(out: OutputStream, type: String, body: JSONObject) =
        workers.execute { try { send(out, type, body) } catch (_: Exception) {} }

    private fun handlePhoneAudioControl(peerId: String, peerName: String, host: String?, output: OutputStream, body: JSONObject) {
        when (body.optString("action")) {
            "start" -> runOnUiThread {
                if (!PhoneAudio.supported()) { note("Phone sound → computer needs Android 10 or newer"); return@runOnUiThread }
                if (!MediaPrefs.phoneAudio(this)) { note("Phone sound → computer is turned off in PearConnect"); return@runOnUiThread }
                if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) != android.content.pm.PackageManager.PERMISSION_GRANTED) {
                    ui?.requestPermissions(arrayOf(Manifest.permission.RECORD_AUDIO), REQUEST_MIC) ?: note("Open PearConnect to allow audio capture")
                    pendingMedia = { handlePhoneAudioControl(peerId, peerName, host, output, body) }
                    return@runOnUiThread
                }
                PhoneAudio.request(this, peerName) { projection ->
                    if (projection == null || android.os.Build.VERSION.SDK_INT < 29) { note("Phone sound sharing wasn't allowed"); return@request }
                    val sink: (() -> FrameSink)? = if (host == null) ({ PacketFrameSink(output) }) else null
                    val ok = mediaStreamer.startPhoneAudio(peerId, host?.let(::mediaHost) ?: "", body.optInt("streamPort", 1765),
                        projection, body.optInt("rate", 48000), body.optInt("channels", 2), sink)
                    note(if (ok) "Sending phone sound to $peerName${if (host == null) " over Bluetooth" else ""}…" else "Phone sound unavailable")
                }
            }
            "stop" -> {
                mediaStreamer.stopPhoneAudio()
                PhoneAudio.release()
            }
        }
    }

    private fun handleCameraControl(peerId: String, host: String?, output: OutputStream, body: JSONObject) {
        when (body.optString("action")) {
            "start" -> runOnUiThread {
                if (!MediaPrefs.camera(this)) { note("Continuity Camera is turned off in PearConnect"); return@runOnUiThread }
                if (checkSelfPermission(Manifest.permission.CAMERA) != android.content.pm.PackageManager.PERMISSION_GRANTED) {
                    ui?.requestPermissions(arrayOf(Manifest.permission.CAMERA), REQUEST_CAMERA) ?: note("Open PearConnect to grant camera permission")
                    pendingMedia = { handleCameraControl(peerId, host, output, body) }
                    return@runOnUiThread
                }
                val sink: (() -> FrameSink)? = if (host == null) ({ PacketFrameSink(output) }) else null
                val ok = mediaStreamer.startCamera(peerId, host?.let(::mediaHost) ?: "", body.optInt("streamPort", 1765),
                    body.optString("lens", "back"), body.optString("resolution", "1280x720"), body.optInt("fps", 24), sink)
                note(if (ok) "Starting Continuity Camera${if (host == null) " over Bluetooth" else ""}…" else "Camera unavailable")
            }
            "update" -> mediaStreamer.updateCamera(
                body.optString("lens").takeIf { it.isNotBlank() },
                if (body.has("torch")) body.optBoolean("torch") else null,
                if (body.has("paused")) body.optBoolean("paused") else null)
            "stop" -> mediaStreamer.stopCamera()
        }
    }

    private fun handleMicControl(peerId: String, host: String?, output: OutputStream, body: JSONObject) {
        when (body.optString("action")) {
            "start" -> runOnUiThread {
                if (!MediaPrefs.mic(this)) { note("Continuity Microphone is turned off in PearConnect"); return@runOnUiThread }
                if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) != android.content.pm.PackageManager.PERMISSION_GRANTED) {
                    ui?.requestPermissions(arrayOf(Manifest.permission.RECORD_AUDIO), REQUEST_MIC) ?: note("Open PearConnect to grant microphone permission")
                    pendingMedia = { handleMicControl(peerId, host, output, body) }
                    return@runOnUiThread
                }
                val sink: (() -> FrameSink)? = if (host == null) ({ PacketFrameSink(output) }) else null
                val ok = mediaStreamer.startMicrophone(peerId, host?.let(::mediaHost) ?: "", body.optInt("streamPort", 1765),
                    body.optInt("sampleRate", 48000), sink)
                note(if (ok) "Starting Continuity Microphone${if (host == null) " over Bluetooth" else ""}…" else "Microphone unavailable")
            }
            "mute" -> mediaStreamer.setMicrophoneMuted(body.optBoolean("muted", true))
            "stop" -> mediaStreamer.stopMicrophone()
        }
    }

    @Volatile private var pendingMedia: (() -> Unit)? = null
    private fun mediaHost(peerHost: String): String = if (peerHost == "127.0.0.1" || peerHost == "localhost") "127.0.0.1" else peerHost

    private fun readLine(input: BufferedInputStream): String? {
        val bytes = java.io.ByteArrayOutputStream()
        while (bytes.size() < 1_048_576) {
            val n = input.read()
            if (n < 0) return if (bytes.size() == 0) null else bytes.toString("UTF-8")
            if (n == 10) return bytes.toString("UTF-8").trimEnd('\r')
            bytes.write(n)
        }
        throw IllegalStateException("packet exceeds 1 MiB")
    }

    private fun send(out: OutputStream, type: String, body: JSONObject) {
        val pkt = JSONObject().put("id", System.currentTimeMillis()).put("type", type).put("body", body)
        synchronized(out) {
            out.write((pkt.toString() + "\n").toByteArray(Charsets.UTF_8)); out.flush()
        }
    }

    private fun pearDropReceiver(output: OutputStream) = PearDropReceiver(
        context = this,
        executor = workers,
        askConsent = { name, size, answer ->
            runOnUiThread {
                val ui = ui ?: run { note("Declined $name from an unpaired device: open PearConnect to accept"); answer(false); return@runOnUiThread }
                AlertDialog.Builder(ui)
                    .setTitle("Receive $name?")
                    .setMessage("PearDrop from a device that is not paired. Size: ${formatBytes(size)}. The file will be saved in Downloads/PearConnect.")
                    .setNegativeButton("Decline") { _, _ -> answer(false) }
                    .setPositiveButton("Receive") { _, _ -> answer(true) }
                    .setOnCancelListener { answer(false) }
                    .show()
            }
        },
        sendResponse = { transferId, accepted ->
            send(output, "pearconnect.airdrop.response", JSONObject()
                .put("transferId", transferId).put("accepted", accepted))
        },
        report = ::note,
    )

    private fun formatBytes(bytes: Long): String = when {
        bytes < 1024 -> "$bytes B"
        bytes < 1024L * 1024 -> "%.1f KB".format(bytes / 1024.0)
        bytes < 1024L * 1024 * 1024 -> "%.1f MB".format(bytes / (1024.0 * 1024))
        else -> "%.2f GB".format(bytes / (1024.0 * 1024 * 1024))
    }

    fun handleShareIntent(intent: Intent) {
        val uri = intent.getParcelableExtra<Uri>(Intent.EXTRA_STREAM)
        if (uri == null) { note("Share did not include a file URI"); return }
        sendUri(uri)
    }

    fun sendUri(uri: Uri) {
        if (!running.get()) startCompanion()
        workers.execute {
            try {
                val peerId = waitForPeer()
                val name = displayName(uri)
                val output = peerOutputs[peerId]
                if (output == null) {
                    // Bluetooth only: stream the file as base64 chunks on the control link.
                    val bt = btOutputs[peerId] ?: throw IllegalStateException("Desktop disconnected")
                    sendChunked(bt, uri, name)
                    return@execute
                }
                val file = File(cacheDir, "share-${UUID.randomUUID()}-${safeName(name)}")
                contentResolver.openInputStream(uri).use { source ->
                    if (source == null) throw IllegalStateException("Cannot read shared file")
                    FileOutputStream(file).use { sink -> source.copyTo(sink) }
                }
                val digest = MessageDigest.getInstance("SHA-256")
                FileInputStream(file).use { stream ->
                    val buffer = ByteArray(64 * 1024)
                    while (true) { val n = stream.read(buffer); if (n < 0) break; digest.update(buffer, 0, n) }
                }
                ServerSocket(0).use { transferServer ->
                    transferServer.soTimeout = 120_000
                    note("Sending $name to ${peers[peerId] ?: "PearConnect desktop"}…")
                    send(output, "pearconnect.airdrop.offer", JSONObject()
                        .put("transferId", UUID.randomUUID().toString())
                        .put("filename", safeName(name)).put("size", file.length())
                        .put("sha256", digest.digest().joinToString("") { "%02x".format(it) })
                        .put("mime", contentResolver.getType(uri) ?: "application/octet-stream")
                        .put("port", transferServer.localPort))
                    var transferred = false
                    while (!transferred) {
                        val client = transferServer.accept()
                        client.use {
                            if (it.inetAddress.hostAddress != peerAddresses[peerId]) {
                                note("Rejected file receiver from an unexpected network address")
                            } else {
                                it.soTimeout = 120_000
                                FileInputStream(file).use { source -> source.copyTo(it.getOutputStream()); it.getOutputStream().flush() }
                                transferred = true
                            }
                        }
                    }
                }
                file.delete()
                note("Sent $name")
            } catch (e: Exception) { note("Share failed: ${e.message}") }
        }
    }

    private fun sendChunked(out: OutputStream, uri: Uri, name: String) {
        val file = File(cacheDir, "share-${UUID.randomUUID()}")
        try {
            val digest = MessageDigest.getInstance("SHA-256")
            contentResolver.openInputStream(uri).use { source ->
                if (source == null) throw IllegalStateException("Cannot read shared file")
                FileOutputStream(file).use { sink ->
                    val buf = ByteArray(64 * 1024)
                    while (true) { val n = source.read(buf); if (n < 0) break; sink.write(buf, 0, n); digest.update(buf, 0, n) }
                }
            }
            val tid = UUID.randomUUID().toString()
            val size = file.length()
            note("Sending $name over Bluetooth (${formatBytes(size)})…")
            send(out, "pearconnect.airdrop.offer", JSONObject()
                .put("transferId", tid).put("filename", safeName(name)).put("size", size)
                .put("sha256", digest.digest().joinToString("") { "%02x".format(it) })
                .put("mime", contentResolver.getType(uri) ?: "application/octet-stream")
                .put("mode", "relay_chunks"))
            var seq = 0
            var sent = 0L
            FileInputStream(file).use { input ->
                val buf = ByteArray(32 * 1024)
                while (true) {
                    val n = input.read(buf); if (n < 0) break
                    send(out, "pearconnect.airdrop.chunk", JSONObject().put("transferId", tid).put("seq", seq++)
                        .put("data", android.util.Base64.encodeToString(buf, 0, n, android.util.Base64.NO_WRAP)).put("eof", false))
                    sent += n
                    if (sent % (1024 * 1024) < n) note("Sending $name · ${formatBytes(sent)} / ${formatBytes(size)}")
                }
            }
            send(out, "pearconnect.airdrop.chunk", JSONObject().put("transferId", tid).put("seq", seq).put("data", "").put("eof", true))
            note("Sent $name")
        } catch (e: Exception) { note("Share failed: ${e.message}") }
        finally { file.delete() }
    }

    /** Push text to the desktop clipboard over whichever link is up. */
    fun sendClipboard(text: String) {
        workers.execute {
            val out = peerOutputs.values.firstOrNull() ?: btOutputs.values.firstOrNull()
            if (out == null) { note("No desktop connected"); return@execute }
            try { send(out, "kdeconnect.clipboard", JSONObject().put("content", text)); note("Clipboard sent to desktop") }
            catch (e: Exception) { note("Clipboard failed: ${e.message}") }
        }
    }

    private fun waitForPeer(): String {
        repeat(120) {
            peerOutputs.keys.firstOrNull()?.let { return it }
            btOutputs.keys.firstOrNull()?.let { return it }
            Thread.sleep(1000)
        }
        throw IllegalStateException("No desktop connected")
    }

    private fun displayName(uri: Uri): String {
        contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { cursor ->
            if (cursor.moveToFirst()) return cursor.getString(0) ?: "shared-file"
        }
        return uri.lastPathSegment?.substringAfterLast('/') ?: "shared-file"
    }

    private fun safeName(name: String): String = name.substringAfterLast('/').substringAfterLast('\\')
        .replace(Regex("[^A-Za-z0-9._ -]"), "_").take(160).ifBlank { "shared-file" }

    private fun sslContext(): SSLContext = SSLContext.getInstance("TLS").apply {
        init(null, arrayOf(object : X509TrustManager {
            override fun getAcceptedIssuers(): Array<X509Certificate> = emptyArray()
            override fun checkClientTrusted(chain: Array<X509Certificate>, authType: String) = Unit
            override fun checkServerTrusted(chain: Array<X509Certificate>, authType: String) = Unit
        }), java.security.SecureRandom())
    }

    private fun fingerprint(socket: SSLSocket): String {
        val cert = socket.session.peerCertificates.first()
        return MessageDigest.getInstance("SHA-256").digest(cert.encoded).joinToString("") { "%02x".format(it) }
    }

    private fun fingerprint(engine: SSLEngine): String {
        val cert = engine.session.peerCertificates.first()
        return MessageDigest.getInstance("SHA-256").digest(cert.encoded).joinToString("") { "%02x".format(it) }
    }

    private fun confirmFirstTrust(peerName: String, fingerprint: String): Boolean {
        val result = booleanArrayOf(false)
        val latch = CountDownLatch(1)
        runOnUiThread {
            val ui = ui ?: run {
                CompanionKeepAliveService.notifyUser(this, "Pair with $peerName?", "Open PearConnect to verify and trust this desktop")
                latch.countDown(); return@runOnUiThread
            }
            AlertDialog.Builder(ui)
                .setTitle("Pair with $peerName?")
                .setMessage("First connection to this desktop. Verify its SHA-256 certificate fingerprint through a trusted channel before pairing:\n\n$fingerprint")
                .setNegativeButton("Decline") { _, _ -> result[0] = false; latch.countDown() }
                .setPositiveButton("Trust and pair") { _, _ -> result[0] = true; latch.countDown() }
                .setOnCancelListener { result[0] = false; latch.countDown() }
                .show()
        }
        return latch.await(2, TimeUnit.MINUTES) && result[0]
    }

    fun note(message: String) {
        android.util.Log.i("PearConnect", message)
        synchronized(logText) {
            logText.append('\n').append(message)
            if (logText.length > 9000) logText.delete(0, logText.length - 9000)
        }
        runOnUiThread { ui?.appendLog(message) }
    }

    private inner class TlsEngineChannel(
        private val wireIn: InputStream,
        private val wireOut: OutputStream,
        val engine: SSLEngine
    ) {
        private var netIn = ByteBuffer.allocate(engine.session.packetBufferSize * 2)
        private var appIn = ByteBuffer.allocate(engine.session.applicationBufferSize * 2).apply { limit(0) }
        val output: OutputStream = object : OutputStream() {
            override fun write(b: Int) = write(byteArrayOf(b.toByte()))
            override fun write(b: ByteArray, off: Int, len: Int) {
                val src = ByteBuffer.wrap(b, off, len)
                synchronized(engine) {
                    while (src.hasRemaining()) {
                        var netOut = ByteBuffer.allocate(engine.session.packetBufferSize * 2)
                        val result = engine.wrap(src, netOut)
                        if (result.status == SSLEngineResult.Status.CLOSED) throw java.io.EOFException("TLS session closed")
                        if (result.status == SSLEngineResult.Status.BUFFER_OVERFLOW) {
                            netOut = ByteBuffer.allocate(engine.session.packetBufferSize * 4)
                            engine.wrap(src, netOut)
                        }
                        netOut.flip()
                        wireOut.write(netOut.array(), netOut.position(), netOut.remaining())
                        wireOut.flush()
                    }
                }
            }
            override fun flush() = wireOut.flush()
            override fun close() { engine.closeOutbound(); wireOut.flush() }
        }
        val inputStream: InputStream = object : InputStream() {
            override fun read(): Int {
                while (!appIn.hasRemaining()) {
                    val appOut = ByteBuffer.allocate(engine.session.applicationBufferSize * 2)
                    var produced = false
                    while (!produced) {
                        if (netIn.position() == 0) readWire()
                        netIn.flip()
                        val result = synchronized(engine) { engine.unwrap(netIn, appOut) }
                        netIn.compact()
                        when (result.status) {
                            SSLEngineResult.Status.CLOSED -> return -1
                            SSLEngineResult.Status.BUFFER_UNDERFLOW -> readWire()
                            SSLEngineResult.Status.BUFFER_OVERFLOW -> throw IllegalStateException("TLS application buffer overflow")
                            SSLEngineResult.Status.OK -> produced = appOut.position() > 0
                        }
                    }
                    appOut.flip(); appIn = appOut
                }
                return appIn.get().toInt() and 0xff
            }
        }

        fun handshake() {
            engine.useClientMode = true
            engine.beginHandshake()
            val empty = ByteBuffer.allocate(0)
            while (true) {
                when (engine.handshakeStatus.name) {
                    "FINISHED", "NOT_HANDSHAKING" -> return
                    "NEED_TASK" -> while (true) (engine.delegatedTask ?: break).run()
                    "NEED_WRAP" -> {
                        val netOut = ByteBuffer.allocate(engine.session.packetBufferSize * 2)
                        synchronized(engine) { engine.wrap(empty, netOut) }
                        netOut.flip(); wireOut.write(netOut.array(), netOut.position(), netOut.remaining()); wireOut.flush()
                    }
                    "NEED_UNWRAP", "NEED_UNWRAP_AGAIN" -> {
                        if (engine.handshakeStatus.name == "NEED_UNWRAP" && netIn.position() == 0) readWire()
                        val appOut = ByteBuffer.allocate(engine.session.applicationBufferSize * 2)
                        netIn.flip()
                        val result = synchronized(engine) { engine.unwrap(netIn, appOut) }
                        netIn.compact()
                        if (result.status == SSLEngineResult.Status.BUFFER_UNDERFLOW) readWire()
                        else if (result.status == SSLEngineResult.Status.CLOSED) throw java.io.EOFException("TLS closed during handshake")
                    }
                    else -> throw IllegalStateException("Unsupported TLS handshake state ${engine.handshakeStatus}")
                }
            }
        }

        fun readLine(): String? {
            val bytes = java.io.ByteArrayOutputStream()
            while (bytes.size() < 1_048_576) {
                val n = inputStream.read()
                if (n < 0) return if (bytes.size() == 0) null else bytes.toString("UTF-8")
                if (n == 10) return bytes.toString("UTF-8").trimEnd('\r')
                bytes.write(n)
            }
            throw IllegalStateException("packet exceeds 1 MiB")
        }

        private fun readWire() {
            if (!netIn.hasRemaining()) {
                val expanded = ByteBuffer.allocate(netIn.capacity() * 2)
                netIn.flip(); expanded.put(netIn); netIn = expanded
            }
            val n = wireIn.read(netIn.array(), netIn.position(), netIn.remaining())
            if (n < 0) throw java.io.EOFException("TLS peer disconnected")
            netIn.position(netIn.position() + n)
        }
    }

    companion object {
        const val PORT = 1716
        const val REQUEST_BT_PERMS = 100
        const val REQUEST_CAMERA = 101
        const val REQUEST_MIC = 102
        /** Must match PEARCONNECT_BT_UUID in PearTools/pearconnect/network_bluetooth.py. */
        private val BT_UUID: UUID = UUID.fromString("a6f1c0de-5e4a-4c4b-9d2a-70ea2c0ec7a1")
    }
}
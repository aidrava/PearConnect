package xyz.pearos.pearconnect

import android.app.NotificationManager
import android.bluetooth.BluetoothManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.telephony.TelephonyManager
import org.json.JSONArray
import org.json.JSONObject
import xyz.pearos.pearconnect.PearAccessibilityService.Route

/** `pearconnect.phone.toggle` and `pearconnect.phone.capabilities`. Replies are sent through [reply]. */
object PhoneControls {
    private val main = Handler(Looper.getMainLooper())
    private val ACTIONS = listOf("lock", "screenshot", "notifications", "quick_settings", "home", "back", "recents", "power_dialog")
    @Volatile private var torchOn = false
    private val SENSORS_OFF_LABELS = listOf("Sensors Off", "Sensors off")
    private val CAMERA_ACCESS_LABELS = listOf("Camera access", "Camera Access", "Camera")
    private val MIC_ACCESS_LABELS = listOf("Microphone access", "Mic access", "Microphone Access", "Microphone")
    private var torchWatched = false

    fun capabilities(ctx: Context): JSONObject {
        val a11y = PearAccessibilityService.instance != null
        val toggles = JSONArray().put("hotspot")
        if (torchCamera(ctx) != null) toggles.put("flashlight")
        if (a11y || Build.VERSION.SDK_INT < 29) toggles.put("wifi")
        if (a11y || Build.VERSION.SDK_INT < 33) toggles.put("bluetooth")
        if (a11y) toggles.put("mobile_data").put("airplane").put("sensors_off")
        if (a11y && Build.VERSION.SDK_INT >= 31) toggles.put("camera_access").put("mic_access")
        if (a11y || dndGranted(ctx)) toggles.put("dnd")
        val actions = JSONArray()
        if (a11y) ACTIONS.filter { Build.VERSION.SDK_INT >= 28 || (it != "lock" && it != "screenshot") }.forEach { actions.put(it) }
        if (!a11y && PhoneActions.canLock(ctx)) actions.put("lock")
        return JSONObject().put("accessibility", a11y).put("toggles", toggles).put("actions", actions)
            .put("phone_audio", Build.VERSION.SDK_INT >= 29)
    }

    @Suppress("DEPRECATION", "MissingPermission")
    fun handle(ctx: Context, peerName: String, body: JSONObject, reply: (JSONObject) -> Unit) {
        val a11y = PearAccessibilityService.instance
        if (body.has("action")) {
            val action = body.optString("action")
            val out = JSONObject().put("action", action)
            val r = when {
                a11y != null -> a11y.globalAction(action)
                action == "lock" && PhoneActions.canLock(ctx) -> { PhoneActions.lock(ctx, peerName); PearAccessibilityService.Result(true) }
                else -> PearAccessibilityService.Result(false, error = "Turn on PearConnect in the phone's Accessibility settings")
            }
            reply(out.put("ok", r.ok).apply { r.error?.let { put("error", it) } })
            return
        }
        val toggle = body.optString("toggle")
        val enable = body.optBoolean("enable", true)
        val done: (PearAccessibilityService.Result) -> Unit = { r ->
            val out = JSONObject().put("toggle", toggle).put("ok", r.ok)
            r.state?.let { out.put("state", it) }
            r.error?.let { out.put("error", it) }
            reply(out)
        }
        val needA11y = PearAccessibilityService.Result(false, error = "Turn on PearConnect in the phone's Accessibility settings")
        when (toggle) {
            "hotspot" -> PhoneActions.setHotspot(ctx, peerName, enable, done)
            "flashlight" -> done(setTorch(ctx, enable))
            "dnd" -> when {
                dndGranted(ctx) -> {
                    ctx.getSystemService(NotificationManager::class.java).setInterruptionFilter(
                        if (enable) NotificationManager.INTERRUPTION_FILTER_PRIORITY else NotificationManager.INTERRUPTION_FILTER_ALL)
                    done(PearAccessibilityService.Result(true, enable))
                }
                a11y != null -> a11y.toggle(listOf(Route.Tile(listOf("Do Not Disturb", "Do not disturb"))), enable,
                    { dndState(ctx) }, done)
                else -> done(PearAccessibilityService.Result(false, error = "Allow Do Not Disturb access for PearConnect"))
            }
            "wifi" -> {
                val wm = ctx.applicationContext.getSystemService(WifiManager::class.java)
                if (Build.VERSION.SDK_INT < 29) {
                    val ok = wm.setWifiEnabled(enable)
                    done(PearAccessibilityService.Result(ok, enable.takeIf { ok }, if (ok) null else "Android refused"))
                } else if (a11y != null) {
                    val intents = listOf(Intent(Settings.ACTION_WIFI_SETTINGS))
                    a11y.toggle(listOf(Route.Screen(intents, listOf("Wi-Fi", "Use Wi-Fi", "WLAN")),
                        Route.Tile(listOf("Wi-Fi", "WLAN"))), enable, { wm.isWifiEnabled }, done)
                } else done(needA11y)
            }
            "bluetooth" -> {
                val adapter = ctx.getSystemService(BluetoothManager::class.java)?.adapter
                if (adapter == null) { done(PearAccessibilityService.Result(false, error = "No Bluetooth")); return }
                if (Build.VERSION.SDK_INT < 33) {
                    val ok = try {
                        if (enable) adapter.enable() else adapter.disable()
                    } catch (_: SecurityException) { false }
                    if (ok) { done(PearAccessibilityService.Result(true, enable)); return }
                }
                if (a11y != null) a11y.toggle(listOf(Route.Screen(listOf(Intent(Settings.ACTION_BLUETOOTH_SETTINGS)),
                    listOf("Bluetooth", "Use Bluetooth")), Route.Tile(listOf("Bluetooth"))), enable, { adapter.isEnabled }, done)
                else done(needA11y)
            }
            "mobile_data" -> if (a11y != null) a11y.toggle(listOf(
                Route.Tile(listOf("Mobile data", "Mobile Data", "Cellular data", "Data")),
                Route.Screen(listOf(Intent(Settings.ACTION_DATA_ROAMING_SETTINGS)), listOf("Mobile data", "Cellular data"))),
                enable, { mobileDataState(ctx) }, done) else done(needA11y)
            "airplane" -> if (a11y != null) a11y.toggle(listOf(
                Route.Tile(listOf("Airplane mode", "Aeroplane mode", "Flight mode")),
                Route.Screen(listOf(Intent(Settings.ACTION_AIRPLANE_MODE_SETTINGS)), listOf("Airplane mode", "Aeroplane mode", "Flight mode"))),
                enable, { Settings.Global.getInt(ctx.contentResolver, Settings.Global.AIRPLANE_MODE_ON, 0) == 1 }, done)
                else done(needA11y)
            // Sensor privacy has no public API: flip the Quick Settings tiles. "Sensors Off" is a developer
            // tile (Developer options → Quick settings developer tiles); camera/mic access tiles are Android 12+.
            "sensors_off" -> if (a11y != null) a11y.toggle(listOf(Route.Tile(SENSORS_OFF_LABELS)), enable, null, done)
                else done(needA11y)
            "camera_access" -> if (a11y != null) a11y.toggle(listOf(Route.Tile(CAMERA_ACCESS_LABELS)), enable, null, done)
                else done(needA11y)
            "mic_access" -> if (a11y != null) a11y.toggle(listOf(Route.Tile(MIC_ACCESS_LABELS)), enable, null, done)
                else done(needA11y)
            else -> done(PearAccessibilityService.Result(false, error = "Unknown toggle $toggle"))
        }
    }

    private fun dndGranted(ctx: Context) = ctx.getSystemService(NotificationManager::class.java).isNotificationPolicyAccessGranted

    private fun dndState(ctx: Context): Boolean =
        ctx.getSystemService(NotificationManager::class.java).currentInterruptionFilter != NotificationManager.INTERRUPTION_FILTER_ALL

    private fun mobileDataState(ctx: Context): Boolean? = try {
        ctx.getSystemService(TelephonyManager::class.java)?.isDataEnabled
    } catch (_: Exception) { null }

    private fun torchCamera(ctx: Context): String? {
        if (!ctx.packageManager.hasSystemFeature(PackageManager.FEATURE_CAMERA_FLASH)) return null
        val cm = ctx.getSystemService(CameraManager::class.java)
        return try {
            cm.cameraIdList.firstOrNull { id ->
                val c = cm.getCameraCharacteristics(id)
                c.get(CameraCharacteristics.FLASH_INFO_AVAILABLE) == true &&
                    c.get(CameraCharacteristics.LENS_FACING) == CameraCharacteristics.LENS_FACING_BACK
            } ?: cm.cameraIdList.firstOrNull { cm.getCameraCharacteristics(it).get(CameraCharacteristics.FLASH_INFO_AVAILABLE) == true }
        } catch (_: Exception) { null }
    }

    private fun setTorch(ctx: Context, enable: Boolean): PearAccessibilityService.Result {
        val id = torchCamera(ctx) ?: return PearAccessibilityService.Result(false, error = "No flashlight")
        val cm = ctx.getSystemService(CameraManager::class.java)
        if (!torchWatched) {
            torchWatched = true
            cm.registerTorchCallback(object : CameraManager.TorchCallback() {
                override fun onTorchModeChanged(cameraId: String, enabled: Boolean) { if (cameraId == id) torchOn = enabled }
            }, main)
        }
        return try {
            cm.setTorchMode(id, enable); torchOn = enable
            PearAccessibilityService.Result(true, enable)
        } catch (e: Exception) {
            PearAccessibilityService.Result(false, torchOn, e.message ?: "Flashlight busy (camera in use?)")
        }
    }
}

/** "Media" switches: what the phone shares with the desktop. Set from the app or by `pearconnect.media.config`. */
object MediaPrefs {
    private fun prefs(ctx: Context) = ctx.getSharedPreferences("identity", Context.MODE_PRIVATE)
    fun camera(ctx: Context) = prefs(ctx).getBoolean("media.camera", true)
    fun mic(ctx: Context) = prefs(ctx).getBoolean("media.mic", true)
    fun phoneAudio(ctx: Context) = prefs(ctx).getBoolean("media.phone_audio", true)

    fun set(ctx: Context, key: String, on: Boolean) = prefs(ctx).edit().putBoolean("media.$key", on).apply()

    fun update(ctx: Context, body: JSONObject) {
        val e = prefs(ctx).edit()
        for (k in listOf("camera", "mic", "phone_audio")) if (body.has(k)) e.putBoolean("media.$k", body.optBoolean(k))
        body.optString("lens").takeIf { it == "back" || it == "front" }?.let { e.putString("media.lens", it) }
        body.optString("resolution").takeIf { it.matches(Regex("\\d+x\\d+")) }?.let { e.putString("media.resolution", it) }
        if (body.has("fps")) e.putInt("media.fps", body.optInt("fps", 24).coerceIn(1, 60))
        e.apply()
    }

    fun toJson(ctx: Context): JSONObject {
        val p = prefs(ctx)
        return JSONObject().put("camera", camera(ctx)).put("mic", mic(ctx)).put("phone_audio", phoneAudio(ctx))
            .put("lens", p.getString("media.lens", "back")).put("resolution", p.getString("media.resolution", "1280x720"))
            .put("fps", p.getInt("media.fps", 24))
    }
}

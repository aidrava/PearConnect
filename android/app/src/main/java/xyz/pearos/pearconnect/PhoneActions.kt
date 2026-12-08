package xyz.pearos.pearconnect

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.admin.DeviceAdminReceiver
import android.app.admin.DevicePolicyManager
import android.content.ClipData
import android.content.ClipboardManager
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.media.AudioAttributes
import android.media.AudioManager
import android.media.MediaPlayer
import android.media.RingtoneManager
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import org.json.JSONObject

/** Remote actions the desktop can trigger: Find Phone, Lock, Clipboard, Hotspot. Transport-agnostic. */
object PhoneActions {
    private const val ALERT_CHANNEL = "pearconnect-alerts"
    private const val RING_ID = 10
    private const val LOCK_ID = 11
    private const val HOTSPOT_ID = 12
    const val ACTION_STOP_RING = "xyz.pearos.pearconnect.STOP_RING"
    private val main = Handler(Looper.getMainLooper())
    private var player: MediaPlayer? = null
    private var savedVolume = -1

    fun ring(ctx: Context, from: String) = main.post {
        if (player != null) return@post
        val am = ctx.getSystemService(AudioManager::class.java)
        savedVolume = am.getStreamVolume(AudioManager.STREAM_ALARM)
        am.setStreamVolume(AudioManager.STREAM_ALARM, am.getStreamMaxVolume(AudioManager.STREAM_ALARM), 0)
        val uri = RingtoneManager.getDefaultUri(RingtoneManager.TYPE_ALARM)
            ?: RingtoneManager.getDefaultUri(RingtoneManager.TYPE_RINGTONE)
        player = try {
            MediaPlayer().apply {
                setAudioAttributes(AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_ALARM)
                    .setContentType(AudioAttributes.CONTENT_TYPE_SONIFICATION).build())
                setDataSource(ctx, uri)
                isLooping = true
                prepare(); start()
            }
        } catch (_: Exception) { null }
        val stop = PendingIntent.getService(ctx, 1,
            Intent(ctx, CompanionKeepAliveService::class.java).setAction(ACTION_STOP_RING),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
        notify(ctx, RING_ID, Notification.Builder(ctx, channel(ctx))
            .setSmallIcon(R.drawable.ic_stat_pearconnect)
            .setContentTitle("$from is looking for this phone")
            .setContentText("Tap to stop ringing")
            .setCategory(Notification.CATEGORY_ALARM)
            .setContentIntent(stop).setDeleteIntent(stop)
            .addAction(Notification.Action.Builder(null, "Stop", stop).build())
            .setOngoing(true).build())
        main.postDelayed({ stopRing(ctx) }, 60_000)
    }

    fun stopRing(ctx: Context) = main.post {
        player?.let { try { it.stop(); it.release() } catch (_: Exception) {} }
        player = null
        if (savedVolume >= 0) {
            ctx.getSystemService(AudioManager::class.java).setStreamVolume(AudioManager.STREAM_ALARM, savedVolume, 0)
            savedVolume = -1
        }
        ctx.getSystemService(NotificationManager::class.java).cancel(RING_ID)
    }

    fun isRinging() = player != null

    fun adminComponent(ctx: Context) = ComponentName(ctx, LockAdminReceiver::class.java)
    fun canLock(ctx: Context) = ctx.getSystemService(DevicePolicyManager::class.java).isAdminActive(adminComponent(ctx))

    fun lock(ctx: Context, from: String) {
        if (canLock(ctx)) {
            ctx.getSystemService(DevicePolicyManager::class.java).lockNow()
            return
        }
        ctx.getSharedPreferences("identity", Context.MODE_PRIVATE).edit().putBoolean("lockWanted", true).apply()
        val open = PendingIntent.getActivity(ctx, 2, Intent(ctx, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
        notify(ctx, LOCK_ID, Notification.Builder(ctx, channel(ctx))
            .setSmallIcon(R.drawable.ic_stat_pearconnect)
            .setContentTitle("$from tried to lock this phone")
            .setContentText("Open PearConnect and allow remote lock to enable it")
            .setContentIntent(open).setAutoCancel(true).build())
    }

    fun setClipboard(ctx: Context, text: String) = main.post {
        ctx.getSystemService(ClipboardManager::class.java).setPrimaryClip(ClipData.newPlainText("PearConnect", text))
    }

    const val PREF_HOTSPOT_SSID = "hotspotSsid"
    const val PREF_HOTSPOT_PSK = "hotspotPsk"

    /** `pearconnect.wifi.hotspot` {"action":"enable"|"disable"} from the desktop. */
    fun hotspotRequest(ctx: Context, from: String, action: String) {
        val enable = action != "disable"
        val before = wifiApOn
        setHotspot(ctx, from, enable) { r ->
            val engine = CompanionKeepAliveService.engine(ctx)
            when {
                // Automation tried and failed: the notification is up as a fallback, tell the desktop why.
                !r.ok && PearAccessibilityService.instance != null ->
                    engine.broadcast("pearconnect.wifi.hotspot", JSONObject().put("state", "error").put("error", r.error ?: "Hotspot switch failed"))
                // Already in the wanted state: the tether watcher won't fire, so report it now.
                r.ok && before == enable -> engine.broadcast("pearconnect.wifi.hotspot", hotspotState(ctx, enable))
            }
        }
    }

    /**
     * Switch the Wi-Fi hotspot. With PearConnect's accessibility service on, open the hotspot screen, flip the
     * switch and go back; otherwise post a "Tap to turn on Hotspot" notification that opens the same screen.
     */
    fun setHotspot(ctx: Context, from: String, enable: Boolean, done: (PearAccessibilityService.Result) -> Unit) {
        watchTether(ctx)
        val a11y = PearAccessibilityService.instance
        if (a11y == null) {
            hotspotNotification(ctx, from, enable)
            done(PearAccessibilityService.Result(false, wifiApOn,
                "Tap the notification on the phone (turn on PearConnect in Accessibility to make this automatic)"))
            return
        }
        a11y.toggle(listOf(PearAccessibilityService.Route.Screen(PearAccessibilityService.tetherIntents(),
            PearAccessibilityService.HOTSPOT_LABELS, drillIn = true)), enable, { wifiApOn }) { r ->
            if (!r.ok) hotspotNotification(ctx, from, enable)
            done(r)
        }
    }

    private fun hotspotNotification(ctx: Context, from: String, enable: Boolean) {
        val target = PearAccessibilityService.tetherIntents().firstOrNull { it.resolveActivity(ctx.packageManager) != null }
            ?: Intent(Settings.ACTION_WIRELESS_SETTINGS)
        val open = PendingIntent.getActivity(ctx, 3, Intent(target).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
        val named = ctx.getSharedPreferences("identity", Context.MODE_PRIVATE).getString(PREF_HOTSPOT_SSID, "").isNullOrBlank().not()
        notify(ctx, HOTSPOT_ID, Notification.Builder(ctx, channel(ctx))
            .setSmallIcon(R.drawable.ic_stat_pearconnect)
            .setContentTitle(if (enable) "Tap to turn on Hotspot" else "Tap to turn off Hotspot")
            .setContentText(if (enable) "$from wants to use your internet. It joins automatically." else "$from is done with your hotspot.")
            .setStyle(Notification.BigTextStyle().bigText(
                if (!enable) "$from is done with your hotspot."
                else if (named) "$from wants to use your internet. Switch on Wi-Fi hotspot and your desktop joins by itself."
                else "$from wants to use your internet. Switch on Wi-Fi hotspot, and save its name and password in PearConnect so your desktop can join by itself."))
            .setContentIntent(open).setAutoCancel(true).build())
    }

    /** Desktop-facing hotspot state, with the name/password the user saved in the app. */
    fun hotspotState(ctx: Context, on: Boolean): JSONObject {
        val o = JSONObject().put("state", if (on) "on" else "off").put("via", "wifi")
        if (on) {
            val prefs = ctx.getSharedPreferences("identity", Context.MODE_PRIVATE)
            prefs.getString(PREF_HOTSPOT_SSID, null)?.takeIf { it.isNotBlank() }?.let { o.put("ssid", it) }
            prefs.getString(PREF_HOTSPOT_PSK, null)?.takeIf { it.isNotEmpty() }?.let { o.put("psk", it).put("security", "wpa-psk") }
        }
        return o
    }

    private var tetherWatch: android.content.BroadcastReceiver? = null
    /** Wi-Fi hotspot / Bluetooth tethering state as last seen (null until Android first tells us). */
    @Volatile var wifiApOn: Boolean? = null; private set
    @Volatile private var btTetherOn: Boolean? = null

    /**
     * Watch Android's tethering state for the life of the process and tell the desktop whenever the Wi-Fi
     * hotspot (or, legacy, Bluetooth tethering) comes on or goes off, so it can join right away.
     */
    fun watchTether(ctx: Context) = main.post {
        if (tetherWatch != null) return@post
        val app = ctx.applicationContext
        val receiver = object : android.content.BroadcastReceiver() {
            override fun onReceive(c: Context, i: Intent) {
                when (i.action) {
                    TETHER_STATE_CHANGED -> {
                        val active = i.getStringArrayListExtra("tetherArray").orEmpty()
                        tetherChanged(app, active.any { it.startsWith("wlan") || it.startsWith("ap") || it.startsWith("swlan") },
                            active.any { it.startsWith("bt") })
                    }
                    WIFI_AP_STATE_CHANGED -> when (i.getIntExtra("wifi_state", 0)) {
                        13 -> tetherChanged(app, true, null)   // WIFI_AP_STATE_ENABLED
                        11 -> tetherChanged(app, false, null)  // WIFI_AP_STATE_DISABLED
                        14 -> if (wifiApOn != true) CompanionKeepAliveService.engine(app).broadcast("pearconnect.wifi.hotspot",
                            JSONObject().put("state", "error").put("error", "The phone couldn't start its hotspot"))
                    }
                }
            }
        }
        tetherWatch = receiver
        val filter = android.content.IntentFilter(TETHER_STATE_CHANGED).apply { addAction(WIFI_AP_STATE_CHANGED) }
        if (android.os.Build.VERSION.SDK_INT >= 33) app.registerReceiver(receiver, filter, Context.RECEIVER_EXPORTED)
        else app.registerReceiver(receiver, filter)
    }

    private fun tetherChanged(app: Context, wifi: Boolean?, bt: Boolean?) {
        val engine = CompanionKeepAliveService.engine(app)
        val prevWifi = wifiApOn
        val prevBt = btTetherOn
        if (wifi != null) wifiApOn = wifi
        if (bt != null) btTetherOn = bt
        // The first (sticky) broadcast only tells us the starting state.
        if (wifi != null && prevWifi != null && wifi != prevWifi) {
            engine.broadcast("pearconnect.wifi.hotspot", hotspotState(app, wifi))
            if (wifi) app.getSystemService(NotificationManager::class.java).cancel(HOTSPOT_ID)
        }
        if (bt != null && prevBt != null && bt != prevBt && wifiApOn != true) {
            engine.broadcast("pearconnect.wifi.hotspot", JSONObject().put("state", if (bt) "on" else "off").put("via", "bluetooth"))
        }
    }

    private const val TETHER_STATE_CHANGED = "android.net.conn.TETHER_STATE_CHANGED"
    private const val WIFI_AP_STATE_CHANGED = "android.net.wifi.WIFI_AP_STATE_CHANGED"

    private fun channel(ctx: Context): String {
        val nm = ctx.getSystemService(NotificationManager::class.java)
        if (nm.getNotificationChannel(ALERT_CHANNEL) == null)
            nm.createNotificationChannel(NotificationChannel(ALERT_CHANNEL, "Desktop requests", NotificationManager.IMPORTANCE_HIGH))
        return ALERT_CHANNEL
    }

    private fun notify(ctx: Context, id: Int, n: Notification) {
        try { ctx.getSystemService(NotificationManager::class.java).notify(id, n) } catch (_: SecurityException) {}
    }
}

/** Device-admin hook used only for the "lock screen now" policy. */
class LockAdminReceiver : DeviceAdminReceiver()

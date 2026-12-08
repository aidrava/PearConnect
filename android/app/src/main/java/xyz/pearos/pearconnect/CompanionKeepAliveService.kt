package xyz.pearos.pearconnect

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build

/** Foreground service that keeps PearConnect listening/announcing on Wi-Fi, hotspot and Bluetooth. */
class CompanionKeepAliveService : Service() {
    override fun onBind(intent: Intent?) = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == PhoneActions.ACTION_STOP_RING) {
            PhoneActions.stopRing(this)
            if (instance?.isRunning == true) return START_STICKY
        }
        val n = notification(this, "PearConnect", "Connects to your desktop over Wi-Fi or Bluetooth")
        if (Build.VERSION.SDK_INT >= 30) {
            // Camera/mic types let Continuity Camera & Mic run with the screen off. Android only grants
            // them while the app is visible (MainActivity re-starts us on every resume); otherwise fall back.
            var types = ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE
            if (checkSelfPermission(android.Manifest.permission.CAMERA) == android.content.pm.PackageManager.PERMISSION_GRANTED)
                types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA
            if (checkSelfPermission(android.Manifest.permission.RECORD_AUDIO) == android.content.pm.PackageManager.PERMISSION_GRANTED)
                types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
            // Phone sound capture: mediaProjection type, only once the user has given consent.
            val attempts = listOfNotNull(
                if (PhoneAudio.active) types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION else null,
                types, ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
            for ((k, t) in attempts.withIndex()) {
                if (k == attempts.lastIndex) startForeground(ONGOING_ID, n, t)
                else try { startForeground(ONGOING_ID, n, t); break } catch (_: Exception) {}
            }
        } else if (Build.VERSION.SDK_INT >= 29) {
            var types = ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE
            if (PhoneAudio.active) types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION
            startForeground(ONGOING_ID, n, types)
        }
        else startForeground(ONGOING_ID, n)
        if (intent?.action == PhoneAudio.ACTION_PROJECTION_READY) PhoneAudio.onServiceReady(this)
        engine(this).start()
        return START_STICKY
    }

    override fun onDestroy() {
        instance?.shutdown()
        super.onDestroy()
    }

    companion object {
        private const val CHANNEL = "pearconnect"
        private const val ONGOING_ID = 1
        @Volatile private var instance: CompanionEngine? = null

        fun engine(ctx: Context): CompanionEngine = instance ?: synchronized(this) {
            instance ?: CompanionEngine(ctx.applicationContext).also { instance = it }
        }

        fun start(ctx: Context) {
            val i = Intent(ctx, CompanionKeepAliveService::class.java)
            if (Build.VERSION.SDK_INT >= 26) ctx.startForegroundService(i) else ctx.startService(i)
        }

        fun stop(ctx: Context) { ctx.stopService(Intent(ctx, CompanionKeepAliveService::class.java)) }

        fun notifyUser(ctx: Context, title: String, text: String) {
            try { ctx.getSystemService(NotificationManager::class.java).notify(2, notification(ctx, title, text)) }
            catch (_: SecurityException) {}
        }

        private fun notification(ctx: Context, title: String, text: String): Notification {
            val nm = ctx.getSystemService(NotificationManager::class.java)
            if (nm.getNotificationChannel(CHANNEL) == null)
                nm.createNotificationChannel(NotificationChannel(CHANNEL, "PearConnect", NotificationManager.IMPORTANCE_LOW))
            val open = PendingIntent.getActivity(ctx, 0, Intent(ctx, MainActivity::class.java),
                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
            return Notification.Builder(ctx, CHANNEL)
                .setSmallIcon(R.drawable.ic_stat_pearconnect)
                .setColor(0xff0a84ff.toInt())
                .setContentTitle(title).setContentText(text)
                .setContentIntent(open).setOngoing(title == "PearConnect")
                .build()
        }
    }
}

/** Restart auto-connect after reboot or app update. */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(ctx: Context, intent: Intent) {
        if (intent.action == Intent.ACTION_BOOT_COMPLETED || intent.action == Intent.ACTION_MY_PACKAGE_REPLACED)
            CompanionKeepAliveService.start(ctx)
    }
}

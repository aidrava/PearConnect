package xyz.pearos.pearconnect

import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper

/**
 * MediaProjection plumbing for "Phone sound → computer". Flow: [request] shows the one-time consent
 * screen (directly, or from a notification when the app is in the background) → [onConsent] makes the
 * keep-alive service foreground with the mediaProjection type (Android 14 requires that first) →
 * [onServiceReady] turns the consent into a MediaProjection and hands it to the waiting caller.
 */
object PhoneAudio {
    private const val CHANNEL = "pearconnect-alerts"
    private const val CONSENT_ID = 13
    const val ACTION_PROJECTION_READY = "xyz.pearos.pearconnect.PROJECTION_READY"

    /** True while the foreground service must carry the mediaProjection type. */
    @Volatile var active = false; private set
    @Volatile var projection: MediaProjection? = null; private set
    @Volatile private var resultCode = 0
    @Volatile private var resultData: Intent? = null
    @Volatile private var onReady: ((MediaProjection?) -> Unit)? = null
    @Volatile var onStopped: (() -> Unit)? = null

    fun supported() = Build.VERSION.SDK_INT >= 29

    fun request(ctx: Context, from: String, ready: (MediaProjection?) -> Unit) {
        if (!supported()) { ready(null); return }
        projection?.let { ready(it); return }
        onReady = ready
        val consent = Intent(ctx, ProjectionConsentActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        // Background activity starts are allowed while our UI is visible or our accessibility service is bound.
        if (CompanionKeepAliveService.engine(ctx).ui != null || PearAccessibilityService.instance != null) {
            try { ctx.startActivity(consent); return } catch (_: Exception) {}
        }
        val nm = ctx.getSystemService(NotificationManager::class.java)
        if (nm.getNotificationChannel(CHANNEL) == null)
            nm.createNotificationChannel(NotificationChannel(CHANNEL, "Desktop requests", NotificationManager.IMPORTANCE_HIGH))
        val open = PendingIntent.getActivity(ctx, 4, consent, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
        try {
            nm.notify(CONSENT_ID, Notification.Builder(ctx, CHANNEL)
                .setSmallIcon(R.drawable.ic_stat_pearconnect)
                .setContentTitle("Play phone sound on $from?")
                .setContentText("Tap to allow PearConnect to send what your phone plays to your desktop")
                .setContentIntent(open).setAutoCancel(true).build())
        } catch (_: SecurityException) {}
    }

    /** From [ProjectionConsentActivity]. */
    fun onConsent(ctx: Context, code: Int, data: Intent?) {
        ctx.getSystemService(NotificationManager::class.java).cancel(CONSENT_ID)
        if (code != Activity.RESULT_OK || data == null) {
            val cb = onReady; onReady = null
            cb?.invoke(null)
            return
        }
        resultCode = code
        resultData = data
        active = true
        val i = Intent(ctx, CompanionKeepAliveService::class.java).setAction(ACTION_PROJECTION_READY)
        try { ctx.startForegroundService(i) } catch (_: Exception) { active = false; resultData = null; onReady?.invoke(null); onReady = null }
    }

    /** From the service, once it is foreground with the mediaProjection type. */
    fun onServiceReady(ctx: Context) {
        val data = resultData ?: return
        resultData = null
        val cb = onReady; onReady = null
        val mp = try {
            ctx.getSystemService(MediaProjectionManager::class.java).getMediaProjection(resultCode, data)
        } catch (_: Exception) { null }
        if (mp == null) { active = false; cb?.invoke(null); return }
        mp.registerCallback(object : MediaProjection.Callback() {
            override fun onStop() {
                if (projection !== mp) return
                projection = null
                active = false
                onStopped?.invoke()
            }
        }, Handler(Looper.getMainLooper()))
        projection = mp
        cb?.invoke(mp)
    }

    fun release() {
        val mp = projection
        projection = null
        active = false
        try { mp?.stop() } catch (_: Exception) {}
    }
}

/** Invisible activity that only shows Android's "start recording or casting?" consent. */
class ProjectionConsentActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        if (savedInstanceState != null) return
        try {
            @Suppress("DEPRECATION")
            startActivityForResult(getSystemService(MediaProjectionManager::class.java).createScreenCaptureIntent(), 1)
        } catch (_: Exception) {
            PhoneAudio.onConsent(this, RESULT_CANCELED, null)
            finish()
        }
    }

    @Deprecated("Deprecated in Java")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        PhoneAudio.onConsent(this, resultCode, data)
        finish()
    }
}

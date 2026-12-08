package xyz.pearos.pearconnect

import android.Manifest
import android.annotation.SuppressLint
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.media.AudioManager
import android.os.Handler
import android.os.Looper
import android.telecom.TelecomManager
import android.telephony.TelephonyManager
import org.json.JSONObject

/**
 * Call continuity: tells the desktop when the phone rings, is answered, or a call is missed
 * (kdeconnect.telephony), and lets the desktop silence or decline the ringing call.
 */
class CallMonitor(private val ctx: Context, private val emit: (String, JSONObject) -> Unit) {
    private val main = Handler(Looper.getMainLooper())
    private var registered = false
    @Volatile private var state = TelephonyManager.EXTRA_STATE_IDLE
    @Volatile private var number = ""
    @Volatile private var answered = false
    @Volatile private var ringSent = false
    @Volatile private var mutedRinger = false

    fun canWatch() = granted(Manifest.permission.READ_PHONE_STATE)
    fun canIdentify() = granted(Manifest.permission.READ_CALL_LOG)
    fun canDecline() = granted(Manifest.permission.ANSWER_PHONE_CALLS)
    private fun granted(p: String) = ctx.checkSelfPermission(p) == PackageManager.PERMISSION_GRANTED

    private val receiver = object : BroadcastReceiver() {
        override fun onReceive(c: Context, i: Intent) {
            val newState = i.getStringExtra(TelephonyManager.EXTRA_STATE) ?: return
            @Suppress("DEPRECATION")
            i.getStringExtra(TelephonyManager.EXTRA_INCOMING_NUMBER)?.takeIf { it.isNotBlank() }?.let { number = it }
            onState(newState)
        }
    }

    @Synchronized fun start() {
        if (registered || !canWatch()) return
        ctx.registerReceiver(receiver, IntentFilter(TelephonyManager.ACTION_PHONE_STATE_CHANGED))
        registered = true
    }

    @Synchronized fun stop() {
        if (!registered) return
        try { ctx.unregisterReceiver(receiver) } catch (_: Exception) {}
        registered = false
    }

    private fun onState(s: String) {
        val previous = state
        state = s
        when (s) {
            TelephonyManager.EXTRA_STATE_RINGING -> {
                answered = false
                // Android broadcasts RINGING twice (without, then with, the number); wait briefly for it.
                main.removeCallbacks(sendRinging)
                if (number.isNotBlank()) main.post(sendRinging) else main.postDelayed(sendRinging, 600)
            }
            TelephonyManager.EXTRA_STATE_OFFHOOK -> if (previous == TelephonyManager.EXTRA_STATE_RINGING) {
                answered = true
                main.removeCallbacks(sendRinging)
                emit("kdeconnect.telephony", packet("talking"))
            }
            TelephonyManager.EXTRA_STATE_IDLE -> {
                main.removeCallbacks(sendRinging)
                if (previous == TelephonyManager.EXTRA_STATE_RINGING && !answered) emit("kdeconnect.telephony", packet("missedCall"))
                if (previous != TelephonyManager.EXTRA_STATE_IDLE)
                    emit("kdeconnect.telephony", packet(if (answered) "talking" else "ringing").put("isCancel", true))
                restoreRinger()
                number = ""; answered = false; ringSent = false
            }
        }
    }

    private val sendRinging = Runnable {
        if (state == TelephonyManager.EXTRA_STATE_RINGING) { ringSent = true; emit("kdeconnect.telephony", packet("ringing")) }
    }

    /** A desktop that connects mid-call should still see the incoming call. */
    fun resendIfActive() { if (state == TelephonyManager.EXTRA_STATE_RINGING && ringSent) main.post(sendRinging) }

    private fun packet(event: String): JSONObject {
        val name = CompanionKeepAliveService.engine(ctx).sms.contactName(number)
        return JSONObject().put("event", event).put("phoneNumber", number.ifBlank { "Unknown number" })
            .put("contactName", name).put("canDecline", canDecline())
    }

    fun silence() = main.post {
        if (state != TelephonyManager.EXTRA_STATE_RINGING) return@post
        try {
            ctx.getSystemService(AudioManager::class.java).adjustStreamVolume(AudioManager.STREAM_RING, AudioManager.ADJUST_MUTE, 0)
            mutedRinger = true
        } catch (_: Exception) {}
    }

    @SuppressLint("MissingPermission")
    fun decline() = main.post {
        if (state != TelephonyManager.EXTRA_STATE_RINGING) return@post
        if (android.os.Build.VERSION.SDK_INT < 28 || !canDecline()) { CompanionKeepAliveService.engine(ctx).note("Allow Phone calls in PearConnect to decline from your desktop"); return@post }
        try { @Suppress("DEPRECATION") ctx.getSystemService(TelecomManager::class.java).endCall() } catch (_: Exception) {}
    }

    private fun restoreRinger() {
        if (!mutedRinger) return
        mutedRinger = false
        try { ctx.getSystemService(AudioManager::class.java).adjustStreamVolume(AudioManager.STREAM_RING, AudioManager.ADJUST_UNMUTE, 0) } catch (_: Exception) {}
    }
}

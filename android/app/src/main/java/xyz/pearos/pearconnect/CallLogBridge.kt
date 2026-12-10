package xyz.pearos.pearconnect

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.database.ContentObserver
import android.os.Handler
import android.os.HandlerThread
import android.provider.CallLog
import org.json.JSONArray
import org.json.JSONObject

/**
 * Call history continuity: pushes call-log rows to the desktop, which keeps them permanently
 * (clearing the phone's log never deletes the desktop copy). Packet: pearconnect.calllog {calls:[…]}.
 * The desktop asks for everything newer than what it holds with pearconnect.calllog.request {since}.
 */
class CallLogBridge(private val ctx: Context, private val emit: (String, JSONObject) -> Unit) {
    private var thread: HandlerThread? = null
    private var observer: ContentObserver? = null
    @Volatile private var lastDate = 0L

    fun canRead() = ctx.checkSelfPermission(Manifest.permission.READ_CALL_LOG) == PackageManager.PERMISSION_GRANTED

    @Synchronized fun start() {
        if (observer != null || !canRead()) return
        lastDate = System.currentTimeMillis() - 60_000
        val t = HandlerThread("pearconnect-calllog").also { it.start() }
        thread = t
        val h = Handler(t.looper)
        val flush = Runnable { send(lastDate - 5_000) }
        observer = object : ContentObserver(h) {
            override fun onChange(selfChange: Boolean) { h.removeCallbacks(flush); h.postDelayed(flush, 800) }
        }.also { ctx.contentResolver.registerContentObserver(CallLog.Calls.CONTENT_URI, true, it) }
    }

    @Synchronized fun stop() {
        observer?.let { ctx.contentResolver.unregisterContentObserver(it) }
        observer = null
        thread?.quitSafely(); thread = null
    }

    /** Sends every call newer than [since] (epoch ms), oldest first, in batches. */
    fun send(since: Long, limit: Int = 20_000) {
        if (!canRead()) return
        val out = mutableListOf<JSONObject>()
        val cols = arrayOf(CallLog.Calls._ID, CallLog.Calls.NUMBER, CallLog.Calls.CACHED_NAME,
            CallLog.Calls.DATE, CallLog.Calls.DURATION, CallLog.Calls.TYPE)
        try {
            ctx.contentResolver.query(CallLog.Calls.CONTENT_URI, cols, "${CallLog.Calls.DATE}>?",
                arrayOf(since.toString()), "${CallLog.Calls.DATE} ASC")?.use { c ->
                // No LIMIT in sortOrder: the call-log provider rejects it ("Invalid token LIMIT").
                val max = limit.coerceIn(1, 50_000)
                while (out.size < max && c.moveToNext()) {
                    out += JSONObject()
                        .put("_id", c.getLong(0))
                        .put("number", c.getString(1).orEmpty())
                        .put("name", c.getString(2).orEmpty())
                        .put("date", c.getLong(3))
                        .put("duration", c.getLong(4))
                        // 1 incoming, 2 outgoing, 3 missed, 4 voicemail, 5 rejected, 6 blocked, 7 answered elsewhere
                        .put("type", c.getInt(5))
                }
            }
        } catch (_: Exception) { return }  // never let a provider error crash the app
        if (out.isEmpty()) return
        lastDate = maxOf(lastDate, out.last().getLong("date"))
        out.chunked(300).forEach { emit("pearconnect.calllog", JSONObject().put("calls", JSONArray(it))) }
    }
}

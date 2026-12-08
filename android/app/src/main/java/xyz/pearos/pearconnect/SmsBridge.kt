package xyz.pearos.pearconnect

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.database.ContentObserver
import android.net.Uri
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.provider.ContactsContract
import android.provider.Telephony
import android.telephony.SmsManager
import org.json.JSONArray
import org.json.JSONObject
import java.util.concurrent.ConcurrentHashMap

/**
 * Messages continuity: syncs SMS threads to the desktop, streams new messages as they arrive or are
 * sent (from any app), and sends texts on the desktop's behalf. Uses the KDE Connect SMS packet shapes.
 */
class SmsBridge(private val ctx: Context, private val emit: (String, JSONObject) -> Unit) {
    private val names = ConcurrentHashMap<String, String>()
    private var thread: HandlerThread? = null
    private var observer: ContentObserver? = null
    @Volatile private var lastId = -1L

    fun canRead() = granted(Manifest.permission.READ_SMS)
    fun canSend() = granted(Manifest.permission.SEND_SMS)
    private fun granted(p: String) = ctx.checkSelfPermission(p) == PackageManager.PERMISSION_GRANTED

    @Synchronized fun start() {
        if (observer != null || !canRead()) return
        lastId = maxId()
        val t = HandlerThread("pearconnect-sms").also { it.start() }
        thread = t
        val h = Handler(t.looper)
        val flush = Runnable { pushNew() }
        observer = object : ContentObserver(h) {
            override fun onChange(selfChange: Boolean) { h.removeCallbacks(flush); h.postDelayed(flush, 400) }
        }.also { ctx.contentResolver.registerContentObserver(Telephony.Sms.CONTENT_URI, true, it) }
    }

    @Synchronized fun stop() {
        observer?.let { ctx.contentResolver.unregisterContentObserver(it) }
        observer = null
        thread?.quitSafely(); thread = null
    }

    /** Latest messages of the most recent threads — what the desktop needs to draw the conversation list. */
    fun sendConversations(threads: Int = 60, perThread: Int = 30) {
        if (!canRead()) return
        val byThread = LinkedHashMap<String, MutableList<JSONObject>>()
        query(null, null, 4000) { m ->
            val list = byThread.getOrPut(m.getString("thread_id")) {
                if (byThread.size >= threads) return@query
                mutableListOf()
            }
            if (list.size < perThread) list += m
        }
        emitBatched(byThread.values.flatten())
    }

    /** Full history of one conversation, requested when the desktop opens it. */
    fun sendThread(threadId: String, limit: Int) {
        if (!canRead() || threadId.isBlank()) return
        val out = mutableListOf<JSONObject>()
        query("${Telephony.Sms.THREAD_ID}=?", arrayOf(threadId), limit.coerceIn(1, 2000)) { out += it }
        emitBatched(out)
    }

    fun send(number: String, text: String) {
        if (number.isBlank() || text.isBlank()) return
        if (!canSend()) { CompanionKeepAliveService.engine(ctx).note("Allow SMS in PearConnect to send texts from your desktop"); return }
        try {
            val manager = if (Build.VERSION.SDK_INT >= 31) ctx.getSystemService(SmsManager::class.java)
                else @Suppress("DEPRECATION") SmsManager.getDefault()
            val parts = manager.divideMessage(text)
            if (parts.size > 1) manager.sendMultipartTextMessage(number, null, parts, null, null)
            else manager.sendTextMessage(number, null, text, null, null)
            // Android records the sent message in the SMS provider; the observer syncs it back with its real id.
        } catch (e: Exception) {
            CompanionKeepAliveService.engine(ctx).note("SMS to $number failed: ${e.message}")
        }
    }

    private fun pushNew() {
        if (!canRead()) return
        val fresh = mutableListOf<JSONObject>()
        // New rows, plus anything touched in the last minute (outbox → sent, read-state changes).
        val since = System.currentTimeMillis() - 60_000
        query("${Telephony.Sms._ID}>? OR ${Telephony.Sms.DATE}>?", arrayOf(lastId.toString(), since.toString()), 200) { fresh += it }
        if (fresh.isEmpty()) return
        lastId = maxOf(lastId, fresh.maxOf { it.getLong("_id") })
        emitBatched(fresh)
    }

    private fun emitBatched(messages: List<JSONObject>) {
        messages.chunked(150).forEach { emit("kdeconnect.sms.messages", JSONObject().put("messages", JSONArray(it))) }
    }

    private fun maxId(): Long = try {
        ctx.contentResolver.query(Telephony.Sms.CONTENT_URI, arrayOf(Telephony.Sms._ID), null, null,
            "${Telephony.Sms._ID} DESC LIMIT 1")?.use { if (it.moveToFirst()) it.getLong(0) else 0L } ?: 0L
    } catch (_: Exception) { 0L }

    private inline fun query(where: String?, args: Array<String>?, limit: Int, each: (JSONObject) -> Unit) {
        val cols = arrayOf(Telephony.Sms._ID, Telephony.Sms.THREAD_ID, Telephony.Sms.ADDRESS, Telephony.Sms.BODY,
            Telephony.Sms.DATE, Telephony.Sms.TYPE, Telephony.Sms.READ)
        try {
            ctx.contentResolver.query(Telephony.Sms.CONTENT_URI, cols, where, args,
                "${Telephony.Sms.DATE} DESC LIMIT $limit")?.use { c ->
                while (c.moveToNext()) {
                    val address = c.getString(2).orEmpty()
                    val kind = c.getInt(5)
                    each(JSONObject()
                        .put("_id", c.getLong(0))
                        .put("thread_id", c.getLong(1).toString())
                        .put("address", address)
                        .put("addresses", JSONArray().put(JSONObject().put("address", address)))
                        .put("contactName", contactName(address))
                        .put("body", c.getString(3).orEmpty())
                        .put("date", c.getLong(4))
                        // 1 = received; sent / outbox / queued / failed all render as "from me".
                        .put("type", if (kind == Telephony.Sms.MESSAGE_TYPE_INBOX) 1 else 2)
                        .put("read", c.getInt(6)))
                }
            }
        } catch (e: SecurityException) { }
    }

    fun contactName(number: String): String {
        if (number.isBlank() || !granted(Manifest.permission.READ_CONTACTS)) return ""
        return names.getOrPut(number) {
            try {
                ctx.contentResolver.query(
                    Uri.withAppendedPath(ContactsContract.PhoneLookup.CONTENT_FILTER_URI, Uri.encode(number)),
                    arrayOf(ContactsContract.PhoneLookup.DISPLAY_NAME), null, null, null
                )?.use { if (it.moveToFirst()) it.getString(0).orEmpty() else "" } ?: ""
            } catch (_: Exception) { "" }
        }
    }
}

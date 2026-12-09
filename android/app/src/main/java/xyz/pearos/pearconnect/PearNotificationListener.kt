package xyz.pearos.pearconnect

import android.app.ActivityOptions
import android.app.Notification
import android.app.RemoteInput
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.Canvas
import android.os.Build
import android.os.Bundle
import android.service.notification.NotificationListenerService
import android.service.notification.StatusBarNotification
import android.util.Base64
import org.json.JSONArray
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap

/**
 * Mirrors phone notifications to the desktop (kdeconnect.notification) with app icon, inline reply
 * and action buttons, and carries out reply / action / dismiss requests coming back from the desktop.
 */
class PearNotificationListener : NotificationListenerService() {
    private class Live(val sbn: StatusBarNotification, val replyId: String?, val reply: Notification.Action?,
                       val actions: List<Notification.Action>, val signature: String)

    private val live = ConcurrentHashMap<String, Live>()          // key -> what we sent
    private val replyKeys = ConcurrentHashMap<String, String>()   // replyId -> key
    private val iconCache = ConcurrentHashMap<String, String>()   // package -> base64 PNG

    private val engine get() = CompanionKeepAliveService.engine(this)

    override fun onListenerConnected() {
        instance = this
        sendAllActive()
    }

    override fun onListenerDisconnected() {
        if (instance === this) instance = null
    }

    override fun onDestroy() {
        if (instance === this) instance = null
        super.onDestroy()
    }

    override fun onNotificationPosted(sbn: StatusBarNotification) {
        if (!engine.links.isEmpty()) publish(sbn, silent = false)
        else remember(sbn)  // still track it so a later reply/dismiss works
    }

    override fun onNotificationRemoved(sbn: StatusBarNotification) {
        val gone = live.remove(sbn.key) ?: return
        gone.replyId?.let(replyKeys::remove)
        engine.broadcast("kdeconnect.notification", JSONObject().put("id", sbn.key).put("isCancel", true))
    }

    /** Send every current notification without popping them up on the desktop. */
    fun sendAllActive() {
        val current = try { activeNotifications } catch (_: Exception) { null } ?: return
        live.clear(); replyKeys.clear()
        current.forEach { publish(it, silent = true) }
    }

    fun reply(replyId: String, message: String) {
        val key = replyKeys[replyId] ?: return engine.note("That notification is gone; can't reply")
        val item = live[key] ?: return
        val action = item.reply ?: return
        try {
            val inputs = action.remoteInputs ?: return
            val results = Bundle().apply { inputs.forEach { putCharSequence(it.resultKey, message) } }
            val fill = Intent().addFlags(Intent.FLAG_RECEIVER_FOREGROUND)
            RemoteInput.addResultsToIntent(inputs, fill, results)
            action.actionIntent.send(this, 0, fill)
            engine.note("Replied to ${appName(item.sbn.packageName)} from your desktop")
        } catch (e: Exception) { engine.note("Reply failed: ${e.message}") }
    }

    fun invokeAction(key: String, title: String) {
        val item = live[key] ?: return
        val action = item.actions.firstOrNull { it.title?.toString() == title } ?: return
        try { action.actionIntent.send() } catch (e: Exception) { engine.note("Action failed: ${e.message}") }
    }

    /** What tapping the notification on the phone does: fire its content intent (opens that
     *  chat/page), else launch its app. Auto-cancel notifications are then removed, as a tap would. */
    fun open(key: String) {
        val sbn = live[key]?.sbn ?: try { activeNotifications?.firstOrNull { it.key == key } } catch (_: Exception) { null }
            ?: return engine.note("That notification is gone")
        val n = sbn.notification
        val opts = if (Build.VERSION.SDK_INT >= 34) ActivityOptions.makeBasic()
            .setPendingIntentBackgroundActivityStartMode(ActivityOptions.MODE_BACKGROUND_ACTIVITY_START_ALLOWED)
            .toBundle() else null
        val opened = n.contentIntent?.let {
            try { it.send(this, 0, null, null, null, null, opts); true } catch (_: Exception) { false }
        } ?: false
        if (!opened) {
            val launch = packageManager.getLaunchIntentForPackage(sbn.packageName)
                ?.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                ?: return engine.note("Couldn't open ${appName(sbn.packageName)}")
            try { startActivity(launch) } catch (e: Exception) { return engine.note("Couldn't open ${appName(sbn.packageName)}: ${e.message}") }
        }
        if (n.flags and Notification.FLAG_AUTO_CANCEL != 0) dismiss(key)
    }

    fun dismiss(key: String) {
        try { cancelNotification(key) } catch (_: Exception) {}
    }

    // ------------------------------------------------------------------ internals

    private fun mirrorable(sbn: StatusBarNotification): Boolean {
        val n = sbn.notification
        if (sbn.packageName == packageName) return false
        if (n.flags and Notification.FLAG_GROUP_SUMMARY != 0) return false
        if (n.flags and Notification.FLAG_LOCAL_ONLY != 0) return false
        if (sbn.isOngoing && n.category != Notification.CATEGORY_CALL) return false  // media players, downloads, etc.
        if (n.category == Notification.CATEGORY_CALL) return false  // calls are mirrored by CallMonitor
        val (title, text) = content(n)
        return title.isNotBlank() || text.isNotBlank()
    }

    private fun content(n: Notification): Pair<String, String> {
        val e = n.extras
        val title = (e.getCharSequence(Notification.EXTRA_CONVERSATION_TITLE)
            ?: e.getCharSequence(Notification.EXTRA_TITLE_BIG)
            ?: e.getCharSequence(Notification.EXTRA_TITLE))?.toString().orEmpty()
        // MessagingStyle: show the latest few lines with senders, like Apple's banners.
        val messages = e.getParcelableArray(Notification.EXTRA_MESSAGES)
        if (!messages.isNullOrEmpty() && android.os.Build.VERSION.SDK_INT >= 30) {
            val lines = Notification.MessagingStyle.Message.getMessagesFromBundleArray(messages).takeLast(3).map {
                val sender = it.senderPerson?.name ?: it.sender
                if (sender != null && sender.toString() != title) "$sender: ${it.text}" else it.text.toString()
            }
            if (lines.isNotEmpty()) return title to lines.joinToString("\n")
        }
        val text = (e.getCharSequence(Notification.EXTRA_BIG_TEXT) ?: e.getCharSequence(Notification.EXTRA_TEXT))
            ?.toString().orEmpty()
        return title to text
    }

    private fun remember(sbn: StatusBarNotification): Live? {
        if (!mirrorable(sbn)) return null
        val n = sbn.notification
        val reply = n.actions?.firstOrNull { a -> a.remoteInputs?.any { it.allowFreeFormInput } == true }
        val actions = n.actions?.filter { it !== reply && !it.title.isNullOrBlank() }.orEmpty().take(3)
        val (title, text) = content(n)
        val previous = live[sbn.key]
        val replyId = if (reply != null) previous?.replyId ?: UUID.randomUUID().toString() else null
        val item = Live(sbn, replyId, reply, actions, "$title\u0000$text")
        live[sbn.key] = item
        replyId?.let { replyKeys[it] = sbn.key }
        return item
    }

    private fun publish(sbn: StatusBarNotification, silent: Boolean) {
        val before = live[sbn.key]?.signature
        val item = remember(sbn) ?: return
        if (!silent && before == item.signature) return  // progress tick or re-post with same content
        val n = sbn.notification
        val (title, text) = content(n)
        val onlyOnce = before != null && n.flags and Notification.FLAG_ONLY_ALERT_ONCE != 0
        val body = JSONObject()
            .put("id", sbn.key)
            .put("appName", appName(sbn.packageName))
            .put("package", sbn.packageName)
            .put("title", title)
            .put("text", text)
            .put("time", sbn.postTime)
            .put("isClearable", sbn.isClearable)
            .put("silent", silent || onlyOnce)
            .put("category", n.category ?: "")
            .put("actions", JSONArray(item.actions.map { it.title.toString() }))
        item.replyId?.let { body.put("requestReplyId", it) }
        icon(sbn.packageName)?.let { body.put("iconPng", it) }
        engine.broadcast("kdeconnect.notification", body)
    }

    private fun appName(pkg: String): String = try {
        packageManager.getApplicationLabel(packageManager.getApplicationInfo(pkg, 0)).toString()
    } catch (_: Exception) { pkg }

    private fun icon(pkg: String): String? = iconCache[pkg] ?: try {
        val d = packageManager.getApplicationIcon(pkg)
        val size = 64
        val bmp = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888)
        d.setBounds(0, 0, size, size); d.draw(Canvas(bmp))
        val out = ByteArrayOutputStream()
        bmp.compress(Bitmap.CompressFormat.PNG, 100, out)
        Base64.encodeToString(out.toByteArray(), Base64.NO_WRAP).also { iconCache[pkg] = it }
    } catch (_: Exception) { null }

    companion object {
        @Volatile var instance: PearNotificationListener? = null
    }
}

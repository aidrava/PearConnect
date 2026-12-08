package xyz.pearos.pearconnect

import android.accessibilityservice.AccessibilityService
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityNodeInfo
import java.util.Locale

/**
 * Lets the desktop flip switches Android keeps away from apps (Wi-Fi hotspot, mobile data, airplane
 * mode, ...) by opening the right Settings screen or Quick Settings, finding the switch by its label,
 * tapping it and going back. Also runs global actions (lock, screenshot, recents, ...).
 * Only does anything when the desktop asks; it never reads screen content otherwise.
 */
class PearAccessibilityService : AccessibilityService() {
    /** ok, final state (if known), error. */
    data class Result(val ok: Boolean, val state: Boolean? = null, val error: String? = null)

    private val main = Handler(Looper.getMainLooper())
    private val jobs = ArrayDeque<() -> Unit>()
    private var busy = false

    override fun onServiceConnected() {
        super.onServiceConnected()
        instance = this
        CompanionKeepAliveService.engine(this).sendCapabilities()
    }

    override fun onUnbind(intent: Intent?): Boolean {
        gone()
        return super.onUnbind(intent)
    }

    override fun onDestroy() {
        gone()
        super.onDestroy()
    }

    private fun gone() {
        if (instance !== this) return
        instance = null
        CompanionKeepAliveService.engine(this).sendCapabilities()
    }

    override fun onAccessibilityEvent(event: AccessibilityEvent?) = Unit
    override fun onInterrupt() = Unit

    // ------------------------------------------------------------------ global actions

    fun globalAction(name: String): Result {
        val id = when (name) {
            "lock" -> if (Build.VERSION.SDK_INT >= 28) GLOBAL_ACTION_LOCK_SCREEN else return Result(false, error = "Needs Android 9")
            "screenshot" -> if (Build.VERSION.SDK_INT >= 28) GLOBAL_ACTION_TAKE_SCREENSHOT else return Result(false, error = "Needs Android 9")
            "notifications" -> GLOBAL_ACTION_NOTIFICATIONS
            "quick_settings" -> GLOBAL_ACTION_QUICK_SETTINGS
            "home" -> GLOBAL_ACTION_HOME
            "back" -> GLOBAL_ACTION_BACK
            "recents" -> GLOBAL_ACTION_RECENTS
            "power_dialog" -> GLOBAL_ACTION_POWER_DIALOG
            else -> return Result(false, error = "Unknown action $name")
        }
        return if (performGlobalAction(id)) Result(true) else Result(false, error = "Android refused $name")
    }

    // ------------------------------------------------------------------ switch automation

    /** One way of reaching a switch: open a Settings screen, or pull down Quick Settings. */
    sealed class Route {
        class Screen(val intents: List<Intent>, val labels: List<String>, val drillIn: Boolean = false) : Route()
        class Tile(val labels: List<String>) : Route()
    }

    /** Try each route in turn until one flips the switch. [current] reads the real state when Android allows. */
    fun toggle(routes: List<Route>, enable: Boolean, current: (() -> Boolean?)?, done: (Result) -> Unit) = enqueue { finish ->
        fun attempt(i: Int, lastError: String?) {
            if (i >= routes.size) { done(Result(false, error = lastError ?: "Switch not found")); finish(); return }
            if (current?.invoke() == enable) { done(Result(true, enable)); finish(); return }
            val next: (Result) -> Unit = { r -> if (r.ok) { done(r); finish() } else attempt(i + 1, r.error) }
            when (val route = routes[i]) {
                is Route.Screen -> runScreen(route, enable, current, next)
                is Route.Tile -> runTile(route, enable, current, next)
            }
        }
        attempt(0, null)
    }

    private fun enqueue(job: (finish: () -> Unit) -> Unit) = main.post {
        jobs.addLast { job { main.post { busy = false; drain() } } }
        drain()
    }

    private fun drain() {
        if (busy) return
        val next = jobs.removeFirstOrNull() ?: return
        busy = true
        next()
    }

    private fun runScreen(route: Route.Screen, enable: Boolean, current: (() -> Boolean?)?, done: (Result) -> Unit) {
        val opened = route.intents.any { intent ->
            try {
                startActivity(Intent(intent).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP)); true
            } catch (_: Exception) { false }
        }
        if (!opened) { done(Result(false, error = "Settings screen unavailable")); return }
        var backs = 1
        var drilled = false
        var tries = 0
        fun leave(r: Result) {
            repeat(backs) { k -> main.postDelayed({ performGlobalAction(GLOBAL_ACTION_BACK) }, 250L * k) }
            main.postDelayed({ done(r) }, 250L * backs + 200)
        }
        fun tick() {
            if (++tries > 24) { leave(Result(false, error = "Couldn't find the switch on this phone")); return }
            val root = rootInActiveWindow
            if (root == null || root.packageName?.toString() == packageName) { main.postDelayed({ tick() }, 350); return }
            val sw = findSwitch(listOf(root), route.labels) ?: if (drilled) firstSwitch(root) else null
            if (sw != null) {
                if (sw.isChecked == enable) { leave(Result(true, enable)); return }
                click(sw)
                main.postDelayed({
                    // The switch flips at once; the real state (e.g. the hotspot) can take seconds to follow.
                    val now = rootInActiveWindow?.let { r -> (findSwitch(listOf(r), route.labels) ?: firstSwitch(r))?.isChecked }
                        ?: current?.invoke()
                    leave(if (now == null || now == enable) Result(true, enable) else Result(false, now, "Switch didn't change"))
                }, 1200)
                return
            }
            if (route.drillIn && !drilled) {
                val entry = findLabel(listOf(root), route.labels)
                if (entry != null && click(entry)) { drilled = true; backs = 2; tries = 0 }
            }
            main.postDelayed({ tick() }, 350)
        }
        main.postDelayed({ tick() }, 600)
    }

    private fun runTile(route: Route.Tile, enable: Boolean, current: (() -> Boolean?)?, done: (Result) -> Unit) {
        performGlobalAction(GLOBAL_ACTION_QUICK_SETTINGS)
        var tries = 0
        fun close(r: Result) {
            main.postDelayed({
                if (Build.VERSION.SDK_INT >= 31) performGlobalAction(GLOBAL_ACTION_DISMISS_NOTIFICATION_SHADE)
                else { performGlobalAction(GLOBAL_ACTION_BACK); main.postDelayed({ performGlobalAction(GLOBAL_ACTION_BACK) }, 200) }
                main.postDelayed({ done(r) }, 500)
            }, 300)
        }
        fun tick() {
            if (++tries > 12) { close(Result(false, error = "Add the ${route.labels.first()} tile to Quick Settings")); return }
            val tile = findTile(roots(), route.labels)
            if (tile == null) { main.postDelayed({ tick() }, 350); return }
            val state = current?.invoke() ?: tileState(tile)
            if (state == enable) { close(Result(true, enable)); return }
            click(tile)
            main.postDelayed({
                val now = if (current?.invoke() == enable) enable else findTile(roots(), route.labels)?.let { tileState(it) }
                close(if (now == null || now == enable) Result(true, enable) else Result(false, now, "Tile didn't change"))
            }, 1200)
        }
        main.postDelayed({ tick() }, 500)
    }

    private fun roots(): List<AccessibilityNodeInfo> {
        val list = ArrayList<AccessibilityNodeInfo>()
        try { windows.mapNotNullTo(list) { it.root } } catch (_: Exception) {}
        rootInActiveWindow?.let { list.add(it) }
        return list
    }

    private fun nodes(roots: List<AccessibilityNodeInfo>): List<AccessibilityNodeInfo> {
        val out = ArrayList<AccessibilityNodeInfo>()
        val queue = ArrayDeque(roots)
        while (queue.isNotEmpty() && out.size < 1500) {
            val n = queue.removeFirst()
            out.add(n)
            for (i in 0 until n.childCount) n.getChild(i)?.let { queue.addLast(it) }
        }
        return out
    }

    private fun labelOf(n: AccessibilityNodeInfo): List<String> =
        listOfNotNull(n.text, n.contentDescription).map { norm(it.toString()) }

    private fun matches(t: String, labels: List<String>) = labels.any { l ->
        val label = norm(l)
        t == label || t == "use $label" || t == "turn on $label"
    }

    private fun findLabel(roots: List<AccessibilityNodeInfo>, labels: List<String>): AccessibilityNodeInfo? {
        val all = nodes(roots)
        // Prefer the most specific label (labels are ordered specific -> generic).
        for (l in labels) all.firstOrNull { n -> labelOf(n).any { matches(it, listOf(l)) } }?.let { return it }
        return null
    }

    /** The switch that belongs to a matching label: the label itself, or a checkable node in the same row. */
    private fun findSwitch(roots: List<AccessibilityNodeInfo>, labels: List<String>): AccessibilityNodeInfo? {
        val all = nodes(roots)
        val hits = labels.flatMap { l -> all.filter { n -> labelOf(n).any { matches(it, listOf(l)) } } }.distinct()
        // Climb from the label towards its row, but never into a list: a row with exactly one switch is the
        // answer; a container with several (e.g. USB/Bluetooth tethering next to the hotspot) is ambiguous.
        for (level in 0..3) for (hit in hits) {
            var a: AccessibilityNodeInfo? = hit
            var blocked = false
            repeat(level) { if (a?.isScrollable == true) blocked = true; a = a?.parent }
            val anc = a ?: continue
            if (blocked || anc.isScrollable) continue
            val checkables = nodes(listOf(anc)).filter { it.isCheckable }
            if (checkables.size == 1) return checkables[0]
        }
        return null
    }

    private fun firstSwitch(root: AccessibilityNodeInfo): AccessibilityNodeInfo? =
        nodes(listOf(root)).firstOrNull { it.isCheckable && it.className?.toString()?.endsWith("Switch") == true }

    private fun findTile(roots: List<AccessibilityNodeInfo>, labels: List<String>): AccessibilityNodeInfo? {
        val all = nodes(roots)
        for (l in labels) {
            val label = norm(l)
            all.firstOrNull { n -> labelOf(n).any { it == label || it.startsWith("$label,") || it.startsWith("$label.") } }
                ?.let { return it }
        }
        return null
    }

    /** Best-effort tile state: checkable flag, else Android 11+ state description, else the "X, On" description. */
    private fun tileState(tile: AccessibilityNodeInfo): Boolean? {
        var n: AccessibilityNodeInfo? = tile
        repeat(3) {
            val node = n ?: return null
            if (node.isCheckable) return node.isChecked
            if (Build.VERSION.SDK_INT >= 30) node.stateDescription?.let { s -> onOff(norm(s.toString()))?.let { v -> return v } }
            node.contentDescription?.let { d -> onOff(norm(d.toString()).substringAfterLast(',').trim())?.let { v -> return v } }
            n = node.parent
        }
        return null
    }

    private fun onOff(s: String): Boolean? = when (s) { "on" -> true; "off" -> false; else -> null }

    private fun click(node: AccessibilityNodeInfo): Boolean {
        var n: AccessibilityNodeInfo? = node
        while (n != null) {
            if (n.isClickable && n.performAction(AccessibilityNodeInfo.ACTION_CLICK)) return true
            n = n.parent
        }
        return false
    }

    companion object {
        @Volatile var instance: PearAccessibilityService? = null; private set

        val HOTSPOT_LABELS = listOf("Portable Wi-Fi hotspot", "Wi-Fi hotspot", "Mobile Hotspot", "Portable hotspot",
            "WLAN hotspot", "Personal hotspot", "Hotspot")

        /** Pixel settings write "Wi‑Fi" with a non-breaking hyphen; compare case- and hyphen-insensitively. */
        fun norm(s: String) = s.replace('‑', '-').replace('‐', '-').replace(' ', ' ')
            .trim().lowercase(Locale.ROOT)

        /** True when the user switched the service on (it may take a moment to bind). */
        fun isEnabled(ctx: Context): Boolean {
            val me = ComponentName(ctx, PearAccessibilityService::class.java)
            val list = Settings.Secure.getString(ctx.contentResolver, Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES) ?: return false
            return list.split(':').any { ComponentName.unflattenFromString(it) == me }
        }

        fun tetherIntents(): List<Intent> = listOf(
            Intent().setComponent(ComponentName("com.android.settings", "com.android.settings.TetherSettings")),
            Intent().setClassName("com.android.settings", "com.android.settings.Settings\$TetherSettingsActivity"),
            Intent(Settings.ACTION_WIRELESS_SETTINGS),
        )
    }
}

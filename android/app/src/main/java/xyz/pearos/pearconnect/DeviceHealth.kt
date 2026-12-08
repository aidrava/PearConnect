package xyz.pearos.pearconnect

import android.app.ActivityManager
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.os.BatteryManager
import android.os.Environment
import android.os.StatFs
import android.os.SystemClock
import org.json.JSONObject
import java.io.File
import java.util.Locale

/** Privacy-conscious phone metrics matching PearConnect's `pearconnect.health` fields. */
object DeviceHealth {
    fun collect(context: Context): JSONObject {
        val memory = context.getSystemService(Context.ACTIVITY_SERVICE) as ActivityManager
        val memInfo = ActivityManager.MemoryInfo().also(memory::getMemoryInfo)
        val stat = StatFs(Environment.getDataDirectory().absolutePath)
        val storageTotal = stat.totalBytes
        val storageFree = stat.availableBytes
        val batteryIntent = context.registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
        val batteryPct = batteryIntent?.getIntExtra(BatteryManager.EXTRA_LEVEL, -1) ?: -1
        val batteryScale = batteryIntent?.getIntExtra(BatteryManager.EXTRA_SCALE, 100) ?: 100
        val batteryStatus = batteryIntent?.getIntExtra(BatteryManager.EXTRA_STATUS, -1) ?: -1
        val batteryTemp = batteryIntent?.getIntExtra(BatteryManager.EXTRA_TEMPERATURE, -1) ?: -1
        val batteryHealth = batteryIntent?.getIntExtra(BatteryManager.EXTRA_HEALTH, -1) ?: -1
        val level = if (batteryPct >= 0 && batteryScale > 0) (batteryPct * 100 / batteryScale) else -1
        val charging = batteryStatus == BatteryManager.BATTERY_STATUS_CHARGING ||
            batteryStatus == BatteryManager.BATTERY_STATUS_FULL

        val health = JSONObject()
            .put("batteryLevel", level)
            .put("isCharging", charging)
            .put("batteryHealth", batteryHealthName(batteryHealth))
            .put("batteryTempC", if (batteryTemp > 0) batteryTemp / 10.0 else JSONObject.NULL)
            .put("cpuTempC", readCpuTemperature()?.let { it } ?: JSONObject.NULL)
            .put("ramTotalMb", memInfo.totalMem / (1024L * 1024L))
            .put("ramUsedMb", (memInfo.totalMem - memInfo.availMem).coerceAtLeast(0) / (1024L * 1024L))
            .put("storageTotalGb", storageTotal / (1024.0 * 1024 * 1024))
            .put("storageUsedGb", (storageTotal - storageFree).coerceAtLeast(0) / (1024.0 * 1024 * 1024))
            .put("networkType", networkType(context))
            .put("uptimeSec", SystemClock.elapsedRealtime() / 1000)
            .put("model", "${android.os.Build.MANUFACTURER} ${android.os.Build.MODEL}".trim())
            .put("os", "Android ${android.os.Build.VERSION.RELEASE}")
            .put("ts", System.currentTimeMillis())
        return health
    }

    private fun networkType(context: Context): String {
        val manager = context.getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager
        val network = manager.activeNetwork ?: return "offline"
        val caps = manager.getNetworkCapabilities(network) ?: return "offline"
        return when {
            caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN) -> "vpn"
            caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> "wifi"
            caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> "cellular"
            caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> "ethernet"
            caps.hasTransport(NetworkCapabilities.TRANSPORT_BLUETOOTH) -> "bluetooth"
            else -> "other"
        }
    }

    /** Best-effort: many Android builds restrict thermal-zone sysfs to system processes. */
    private fun readCpuTemperature(): Double? {
        val files = File("/sys/class/thermal").listFiles()?.sortedBy { it.name }.orEmpty()
            .flatMap { zone -> listOf(File(zone, "temp")) }
        for (file in files) {
            val raw = try { file.readText().trim().toDoubleOrNull() } catch (_: Exception) { null } ?: continue
            val celsius = when {
                raw > 100_000 -> raw / 1000.0
                raw > 1000 -> raw / 1000.0
                raw > 125 -> raw / 10.0
                else -> raw
            }
            if (celsius in 5.0..125.0) return String.format(Locale.US, "%.1f", celsius).toDouble()
        }
        return null
    }

    private fun batteryHealthName(health: Int): String = when (health) {
        BatteryManager.BATTERY_HEALTH_GOOD -> "Good"
        BatteryManager.BATTERY_HEALTH_OVERHEAT -> "Overheat"
        BatteryManager.BATTERY_HEALTH_DEAD -> "Dead"
        BatteryManager.BATTERY_HEALTH_OVER_VOLTAGE -> "Over voltage"
        BatteryManager.BATTERY_HEALTH_UNSPECIFIED_FAILURE -> "Failure"
        BatteryManager.BATTERY_HEALTH_COLD -> "Cold"
        else -> "Unknown"
    }
}

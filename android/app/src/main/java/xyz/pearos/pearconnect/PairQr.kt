package xyz.pearos.pearconnect

import java.net.InetAddress
import java.net.URI

data class PairQr(val host: String, val port: Int, val deviceId: String, val name: String) {
    companion object {
        fun parse(raw: String): PairQr? {
            return try {
                val uri = URI(raw.trim())
                if (!uri.scheme.equals("pearconnect", true) || uri.host != "pair") return null
                val query = uri.rawQuery.orEmpty().split('&').mapNotNull { pair ->
                    val bits = pair.split('=', limit = 2)
                    if (bits.size != 2) null else java.net.URLDecoder.decode(bits[0], "UTF-8") to
                        java.net.URLDecoder.decode(bits[1], "UTF-8")
                }.toMap()
                val host = query["host"]?.trim().orEmpty()
                val port = query["port"]?.toIntOrNull() ?: return null
                val deviceId = query["device_id"]?.trim().orEmpty()
                if (host.isBlank() || !isNumericAddress(host) || port != 1716 || deviceId.isBlank()) return null
                val address = InetAddress.getByName(host)
                if (address.isAnyLocalAddress || address.isLoopbackAddress || address.isMulticastAddress) return null
                PairQr(host, port, deviceId, query["name"]?.trim().orEmpty())
            } catch (_: Exception) { null }
        }

        private fun isNumericAddress(value: String): Boolean {
            if (value.contains(':')) return value.matches(Regex("[0-9a-fA-F:.]+"))
            val octets = value.split('.')
            return octets.size == 4 && octets.all { part -> part.toIntOrNull()?.let { it in 0..255 } == true }
        }
    }
}

package xyz.pearos.pearconnect

import android.content.ContentValues
import android.content.Context
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.MediaStore
import android.util.Base64
import org.json.JSONObject
import java.io.File
import java.io.FileOutputStream
import java.io.OutputStream
import java.net.InetSocketAddress
import java.net.Socket
import java.security.MessageDigest
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.Executor

/**
 * Receives PearDrop files and verifies them before publishing to Downloads/PearConnect.
 *
 * Two payload modes:
 *  - "tcp": the offer carries a port; we pull the bytes over a direct LAN socket.
 *  - "relay_chunks": base64 `pearconnect.airdrop.chunk` packets arrive on the control link
 *    (Bluetooth, relay). The desktop streams them right after the offer, so they are buffered
 *    into a pending Downloads item and only published once consent is given and SHA-256 matches.
 */
class PearDropReceiver(
    private val context: Context,
    private val executor: Executor,
    private val askConsent: (String, Long, (Boolean) -> Unit) -> Unit,
    private val sendResponse: (String, Boolean) -> Unit,
    private val report: (String) -> Unit,
) {
    private class Target(val uri: Uri?, val file: File?, val output: OutputStream)

    private class ChunkState(
        val name: String, val size: Long, val sha256: String, val peerName: String,
        val target: Target, val digest: MessageDigest,
    ) {
        var received = 0L
        var accepted: Boolean? = null
        var eof = false
        var failed: String? = null
    }

    fun handleOffer(body: JSONObject, peerName: String, peerAddress: String, trusted: Boolean) {
        val transferId = body.optString("transferId")
        val fileName = safeName(body.optString("filename", "shared-file"))
        val size = body.optLong("size", -1L)
        val port = body.optInt("port", 0)
        val mime = body.optString("mime", "application/octet-stream")
        val sha256 = body.optString("sha256").lowercase()
        val chunked = body.optString("mode") == "relay_chunks" || port == 0
        val validBase = transferId.isNotBlank() && size >= 0 && sha256.matches(Regex("[0-9a-f]{64}"))
        if (!validBase || (!chunked && (port !in 1..65535 || peerAddress.isBlank()))) {
            report("Rejected invalid PearDrop offer from $peerName")
            if (transferId.isNotBlank()) sendResponse(transferId, false)
            return
        }
        if (chunked) {
            try {
                val state = ChunkState(fileName, size, sha256, peerName, openPending(transferId, mime),
                    MessageDigest.getInstance("SHA-256"))
                chunkTransfers[transferId] = state
                report("Receiving $fileName from $peerName over Bluetooth…")
            } catch (e: Exception) {
                report("PearDrop failed for $fileName: ${e.message}")
                sendResponse(transferId, false)
                return
            }
        }
        val accept: (Boolean) -> Unit = { accepted ->
            sendResponse(transferId, accepted)
            if (chunked) {
                chunkTransfers[transferId]?.let { st -> synchronized(st) { st.accepted = accepted; finishIfReady(transferId, st) } }
            } else if (accepted) executor.execute { receiveTcp(transferId, fileName, size, port, mime, sha256, peerAddress, peerName) }
            if (!accepted) report("Declined $fileName from $peerName")
        }
        if (trusted) {
            report("Accepting $fileName from paired device $peerName")
            accept(true)
        } else askConsent(fileName, size, accept)
    }

    /** Handle one `pearconnect.airdrop.chunk` packet. */
    fun handleChunk(body: JSONObject) {
        val id = body.optString("transferId")
        val st = chunkTransfers[id] ?: return
        synchronized(st) {
            if (st.failed != null) return
            try {
                val data = body.optString("data")
                if (data.isNotEmpty()) {
                    val raw = Base64.decode(data, Base64.DEFAULT)
                    st.received += raw.size
                    if (st.received > st.size) throw IllegalStateException("Transfer exceeded the announced size")
                    st.target.output.write(raw)
                    st.digest.update(raw)
                    if (st.received % PROGRESS_STEP < raw.size)
                        report("Receiving ${st.name} · ${formatBytes(st.received)} / ${formatBytes(st.size)}")
                }
                if (body.optBoolean("eof")) { st.eof = true; finishIfReady(id, st) }
            } catch (e: Exception) {
                st.failed = e.message ?: "transfer error"
                chunkTransfers.remove(id)
                discard(st.target)
                report("PearDrop failed for ${st.name}: ${st.failed}")
            }
        }
    }

    private fun finishIfReady(id: String, st: ChunkState) {
        if (st.failed != null) return
        when {
            st.accepted == false -> { chunkTransfers.remove(id); discard(st.target) }
            st.accepted == true && st.eof -> {
                chunkTransfers.remove(id)
                try {
                    st.target.output.close()
                    if (st.received != st.size) throw IllegalStateException("Incomplete transfer (${st.received} of ${st.size} bytes)")
                    val actual = st.digest.digest().joinToString("") { "%02x".format(it) }
                    if (actual != st.sha256) throw IllegalStateException("SHA-256 verification failed")
                    report(publish(st.target, st.name, st.received))
                } catch (e: Exception) {
                    discard(st.target)
                    report("PearDrop failed for ${st.name}: ${e.message}")
                }
            }
        }
    }

    private fun receiveTcp(id: String, name: String, expectedSize: Long, port: Int, mime: String,
                           sha256: String, peerAddress: String, peerName: String) {
        var target: Target? = null
        try {
            target = openPending(id, mime)
            report("Receiving $name from $peerName…")
            val digest = MessageDigest.getInstance("SHA-256")
            var received = 0L
            Socket().use { socket ->
                socket.tcpNoDelay = true
                socket.connect(InetSocketAddress(peerAddress, port), CONNECT_TIMEOUT_MS)
                socket.soTimeout = READ_TIMEOUT_MS
                socket.getInputStream().use { input ->
                    target.output.use { sink ->
                        val buffer = ByteArray(64 * 1024)
                        while (true) {
                            val n = input.read(buffer)
                            if (n < 0) break
                            received += n
                            if (received > expectedSize) throw IllegalStateException("Transfer exceeded the announced size")
                            sink.write(buffer, 0, n)
                            digest.update(buffer, 0, n)
                            if (received % PROGRESS_STEP < n) report("Receiving $name · ${formatBytes(received)} / ${formatBytes(expectedSize)}")
                        }
                    }
                }
            }
            if (received != expectedSize) throw IllegalStateException("Incomplete transfer ($received of $expectedSize bytes)")
            val actualSha = digest.digest().joinToString("") { "%02x".format(it) }
            if (actualSha != sha256) throw IllegalStateException("SHA-256 verification failed")
            report(publish(target, name, received))
        } catch (e: Exception) {
            target?.let(::discard)
            report("PearDrop failed for $name: ${e.message ?: "transfer error"}")
        }
    }

    private fun openPending(id: String, mime: String): Target {
        return if (Build.VERSION.SDK_INT >= 29) {
            val values = ContentValues().apply {
                put(MediaStore.Downloads.DISPLAY_NAME, ".$id.part")
                put(MediaStore.Downloads.MIME_TYPE, mime)
                put(MediaStore.Downloads.RELATIVE_PATH, "${Environment.DIRECTORY_DOWNLOADS}/PearConnect")
                put(MediaStore.Downloads.IS_PENDING, 1)
            }
            val uri = context.contentResolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
                ?: throw IllegalStateException("Could not create a Downloads item")
            val out = context.contentResolver.openOutputStream(uri, "w")
                ?: throw IllegalStateException("Could not open the Downloads item")
            Target(uri, null, out)
        } else {
            @Suppress("DEPRECATION")
            val directory = File(Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS), "PearConnect")
            if (!directory.exists() && !directory.mkdirs()) throw IllegalStateException("Could not create Downloads/PearConnect")
            val file = File(directory, ".$id.part")
            Target(null, file, FileOutputStream(file))
        }
    }

    private fun publish(target: Target, name: String, size: Long): String {
        if (target.uri != null) {
            val finalName = uniqueDisplayName(name)
            val updated = ContentValues().apply {
                put(MediaStore.Downloads.DISPLAY_NAME, finalName)
                put(MediaStore.Downloads.IS_PENDING, 0)
            }
            if (context.contentResolver.update(target.uri, updated, null, null) != 1)
                throw IllegalStateException("Could not publish the verified Downloads item")
            return "Received $finalName · ${formatBytes(size)} · saved to Downloads/PearConnect"
        }
        val finalFile = uniqueLegacyFile(name)
        if (!target.file!!.renameTo(finalFile)) throw IllegalStateException("Could not move the verified file into Downloads")
        return "Received ${finalFile.name} · ${formatBytes(size)} · saved to ${finalFile.parent}"
    }

    private fun discard(target: Target) {
        try { target.output.close() } catch (_: Exception) { }
        target.uri?.let { try { context.contentResolver.delete(it, null, null) } catch (_: Exception) { } }
        target.file?.let { try { it.delete() } catch (_: Exception) { } }
    }

    private fun uniqueDisplayName(name: String): String {
        val base = name.substringBeforeLast('.', name)
        val ext = if (name.contains('.')) ".${name.substringAfterLast('.')}" else ""
        var candidate = name
        var index = 1
        while (true) {
            val selection = "${MediaStore.Downloads.DISPLAY_NAME}=? AND ${MediaStore.Downloads.RELATIVE_PATH}=?"
            val args = arrayOf(candidate, "${Environment.DIRECTORY_DOWNLOADS}/PearConnect/")
            val exists = context.contentResolver.query(MediaStore.Downloads.EXTERNAL_CONTENT_URI,
                arrayOf(MediaStore.Downloads._ID), selection, args, null).use { it?.count ?: 0 } > 0
            if (!exists) return candidate
            candidate = "$base ($index)$ext"
            index++
        }
    }

    private fun uniqueLegacyFile(name: String): File {
        @Suppress("DEPRECATION")
        val directory = File(Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS), "PearConnect")
        val base = name.substringBeforeLast('.', name)
        val ext = if (name.contains('.')) ".${name.substringAfterLast('.')}" else ""
        var candidate = File(directory, name)
        var index = 1
        while (candidate.exists()) candidate = File(directory, "$base ($index)${ext}").also { index++ }
        return candidate
    }

    private fun safeName(raw: String): String {
        val leaf = raw.substringAfterLast('/').substringAfterLast('\\').trim()
        return leaf.replace(Regex("[^A-Za-z0-9._ -]"), "_").take(160).ifBlank { "shared-file" }
    }

    private fun formatBytes(value: Long): String {
        if (value < 1024) return "$value B"
        var amount = value.toDouble()
        val units = listOf("KB", "MB", "GB", "TB")
        for (unit in units) {
            amount /= 1024.0
            if (amount < 1024.0 || unit == "TB") return "%.1f %s".format(amount, unit)
        }
        return "$value B"
    }

    companion object {
        private const val CONNECT_TIMEOUT_MS = 10_000
        private const val READ_TIMEOUT_MS = 120_000
        private const val PROGRESS_STEP = 1_048_576L
        /** Shared across receiver instances: chunks arrive on later packets than the offer. */
        private val chunkTransfers = ConcurrentHashMap<String, ChunkState>()
    }
}

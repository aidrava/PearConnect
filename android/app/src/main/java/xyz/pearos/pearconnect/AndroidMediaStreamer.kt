package xyz.pearos.pearconnect

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.graphics.ImageFormat
import android.graphics.Rect
import android.graphics.SurfaceTexture
import android.graphics.YuvImage
import android.hardware.Camera
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.MediaRecorder
import android.media.projection.MediaProjection
import android.os.SystemClock
import java.io.BufferedOutputStream
import java.io.ByteArrayOutputStream
import java.io.Closeable
import java.io.DataOutputStream
import java.net.InetSocketAddress
import java.net.Socket
import java.security.MessageDigest
import java.security.cert.CertificateException
import java.util.Locale
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import javax.net.ssl.SSLContext
import javax.net.ssl.SSLSocket
import javax.net.ssl.X509TrustManager
import java.security.cert.X509Certificate

/**
 * Android side of PearConnect Continuity Camera and Microphone.
 *
 * Each direct media connection is TLS protected and pins the desktop certificate previously
 * accepted by MainActivity (`identity` SharedPreferences, key `fp:<peerId>`). Frames after TLS
 * use the Linux receiver's wire format: u8 kind, u32be device-id byte length, UTF-8 device ID,
 * u32be payload length, then JPEG (kind 1) or mono PCM16LE (kind 3).
 *
 * The owner must request CAMERA / RECORD_AUDIO at runtime before calling the matching start
 * method. `startCamera` and `startMicrophone` return false when their permission is missing.
 */
/** Where media frames go: a dedicated TLS TCP stream (Wi-Fi/USB) or packets on the control link (Bluetooth). */
interface FrameSink : Closeable {
    /** True when frames should be smaller (slow link). */
    val constrained: Boolean get() = false
    fun writeFrame(kind: Int, payload: ByteArray)
}

class AndroidMediaStreamer(
    context: Context,
    private val deviceId: String,
    private val onStatus: (String) -> Unit = {},
) : Closeable {
    private val appContext = context.applicationContext
    private val prefs = appContext.getSharedPreferences("identity", Context.MODE_PRIVATE)
    private val cameraExecutor: ExecutorService = Executors.newSingleThreadExecutor()
    private val micExecutor: ExecutorService = Executors.newSingleThreadExecutor()
    private val cameraLock = Any()
    private val micLock = Any()
    private val cameraFramePending = AtomicBoolean(false)

    @Volatile private var cameraGeneration = 0
    @Volatile private var micGeneration = 0
    @Volatile private var camera: Camera? = null
    @Volatile private var cameraSession: FrameSink? = null
    @Volatile private var cameraSinkFactory: (() -> FrameSink)? = null
    @Volatile private var cameraPaused = false
    @Volatile private var cameraTorch = false
    @Volatile private var cameraLens = "back"
    @Volatile private var cameraFps = 24
    @Volatile private var cameraPeerId = ""
    @Volatile private var cameraHost = ""
    @Volatile private var cameraPort = 1765
    @Volatile private var cameraResolution = "1280x720"
    @Volatile private var micRecord: AudioRecord? = null
    @Volatile private var micSession: FrameSink? = null
    @Volatile private var micMuted = false

    fun hasCameraPermission(): Boolean =
        appContext.checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED

    fun hasMicrophonePermission(): Boolean =
        appContext.checkSelfPermission(Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED

    /** Start a JPEG camera stream. Returns false if CAMERA permission has not been granted. */
    fun startCamera(
        peerId: String,
        host: String,
        port: Int,
        lens: String = "back",
        resolution: String = "1280x720",
        fps: Int = 24,
        sinkFactory: (() -> FrameSink)? = null,
    ): Boolean {
        if (!hasCameraPermission()) return false
        if (sinkFactory == null && (host.isBlank() || port !in 1..65535)) {
            onStatus("Camera stream has an invalid desktop address")
            return false
        }
        val generation: Int
        synchronized(cameraLock) {
            stopCameraLocked()
            generation = ++cameraGeneration
            cameraPeerId = peerId
            cameraHost = host
            cameraPort = port
            cameraLens = lens
            cameraFps = fps.coerceIn(1, 30)
            cameraResolution = resolution
            cameraSinkFactory = sinkFactory
            cameraPaused = false
            cameraTorch = false
        }
        cameraExecutor.execute {
            var opened: Camera? = null
            var session: FrameSink? = null
            try {
                session = sinkFactory?.invoke() ?: MediaSocket(appContext, peerId, host, port, deviceId)
                synchronized(cameraLock) {
                    if (generation != cameraGeneration) {
                        session.close()
                        return@execute
                    }
                    cameraSession = session
                }

                opened = openCamera(lens, resolution, cameraFps)
                synchronized(cameraLock) {
                    if (generation != cameraGeneration) {
                        opened.release()
                        session.close()
                        return@execute
                    }
                    camera = opened
                }

                val params = opened.parameters
                val size = params.previewSize
                val frameBuffer = ByteArray(size.width * size.height * ImageFormat.getBitsPerPixel(params.previewFormat) / 8)
                opened.addCallbackBuffer(frameBuffer)
                opened.setPreviewCallbackWithBuffer { bytes, activeCamera ->
                    if (bytes == null || generation != cameraGeneration) return@setPreviewCallbackWithBuffer
                    try {
                        if (!cameraPaused && shouldSendFrame()) {
                            val frame = bytes.copyOf(bytes.size)
                            if (cameraFramePending.compareAndSet(false, true)) {
                                cameraExecutor.execute {
                                    try {
                                        if (generation == cameraGeneration && !cameraPaused) {
                                            val jpeg = nv21ToJpeg(frame, size.width, size.height, if (session.constrained) 45 else 72)
                                            if (jpeg != null) session.writeFrame(FRAME_VIDEO_JPEG, jpeg)
                                        }
                                    } catch (e: Exception) {
                                        android.util.Log.e("PearConnect", "Camera frame write failed", e)
                                        onStatus("Camera stream stopped: ${e.message ?: "connection lost"}")
                                        stopCamera()
                                    } finally {
                                        cameraFramePending.set(false)
                                    }
                                }
                            }
                        }
                    } catch (e: Exception) {
                        onStatus("Camera frame unavailable: ${e.message ?: e.javaClass.simpleName}")
                    }
                    if (generation == cameraGeneration) {
                        try { activeCamera.addCallbackBuffer(frameBuffer.copyOf(bytes.size)) } catch (_: Exception) { }
                    }
                }
                opened.setPreviewTexture(SurfaceTexture(0))
                opened.startPreview()
                applyTorch()
                onStatus("Continuity Camera streaming to desktop")
            } catch (e: Exception) {
                try { opened?.setPreviewCallbackWithBuffer(null) } catch (_: Exception) { }
                try { opened?.stopPreview() } catch (_: Exception) { }
                try { opened?.release() } catch (_: Exception) { }
                try { session?.close() } catch (_: Exception) { }
                synchronized(cameraLock) {
                    if (generation == cameraGeneration) {
                        camera = null
                        cameraSession = null
                    }
                }
                onStatus("Continuity Camera unavailable: ${e.message ?: e.javaClass.simpleName}")
            }
        }
        return true
    }

    /** Apply the update fields sent by PearConnect's camera control packet. */
    fun updateCamera(lens: String? = null, torch: Boolean? = null, paused: Boolean? = null) {
        synchronized(cameraLock) {
            if (lens != null && lens != cameraLens && camera != null) {
                val peerId = cameraPeerId
                val host = cameraHost
                val port = cameraPort
                val resolution = cameraResolution
                val fps = cameraFps
                startCamera(peerId, host, port, lens, resolution, fps, cameraSinkFactory)
                return
            }
            if (torch != null) cameraTorch = torch
            if (paused != null) cameraPaused = paused
            applyTorch()
        }
    }

    fun stopCamera() {
        synchronized(cameraLock) { stopCameraLocked() }
    }

    private fun stopCameraLocked() {
        cameraGeneration++
        val cam = camera
        camera = null
        try { cam?.setPreviewCallbackWithBuffer(null) } catch (_: Exception) { }
        try { cam?.stopPreview() } catch (_: Exception) { }
        try { cam?.release() } catch (_: Exception) { }
        val stream = cameraSession
        cameraSession = null
        try { stream?.close() } catch (_: Exception) { }
        cameraPaused = false
    }

    /** Start 16-bit little-endian mono microphone audio at the requested sample rate. */
    fun startMicrophone(peerId: String, host: String, port: Int, sampleRate: Int = 48_000,
                        sinkFactory: (() -> FrameSink)? = null): Boolean {
        if (!hasMicrophonePermission()) return false
        if (sinkFactory == null && (host.isBlank() || port !in 1..65535)) {
            onStatus("Microphone stream has an invalid desktop address")
            return false
        }
        val generation: Int
        synchronized(micLock) {
            stopMicrophoneLocked()
            generation = ++micGeneration
            micMuted = false
        }
        micExecutor.execute {
            var record: AudioRecord? = null
            var session: FrameSink? = null
            try {
                val rate = sampleRate.coerceIn(8_000, 48_000)
                val minBytes = AudioRecord.getMinBufferSize(
                    rate, AudioFormat.CHANNEL_IN_MONO, AudioFormat.ENCODING_PCM_16BIT
                )
                if (minBytes <= 0) throw IllegalStateException("Audio input is unavailable")
                session = sinkFactory?.invoke() ?: MediaSocket(appContext, peerId, host, port, deviceId)
                synchronized(micLock) {
                    if (generation != micGeneration) {
                        session.close()
                        return@execute
                    }
                    micSession = session
                }
                record = AudioRecord(
                    MediaRecorder.AudioSource.MIC,
                    rate,
                    AudioFormat.CHANNEL_IN_MONO,
                    AudioFormat.ENCODING_PCM_16BIT,
                    maxOf(minBytes * 2, rate / 5),
                )
                if (record.state != AudioRecord.STATE_INITIALIZED) {
                    throw IllegalStateException("Android could not initialize microphone input")
                }
                synchronized(micLock) {
                    if (generation != micGeneration) {
                        record.release()
                        session.close()
                        return@execute
                    }
                    micRecord = record
                }
                record.startRecording()
                onStatus("Continuity Microphone streaming to desktop")
                val pcm = ByteArray(maxOf(4096, minBytes / 4).coerceAtMost(16 * 1024))
                while (generation == micGeneration) {
                    val count = record.read(pcm, 0, pcm.size, AudioRecord.READ_BLOCKING)
                    if (count == AudioRecord.ERROR_DEAD_OBJECT || count == AudioRecord.ERROR_INVALID_OPERATION) {
                        throw IllegalStateException("Microphone input stopped")
                    }
                    if (count > 0 && !micMuted) session.writeFrame(FRAME_AUDIO_PCM, pcm.copyOf(count))
                }
            } catch (e: Exception) {
                if (generation == micGeneration) onStatus("Continuity Microphone stopped: ${e.message ?: e.javaClass.simpleName}")
            } finally {
                try { record?.stop() } catch (_: Exception) { }
                try { record?.release() } catch (_: Exception) { }
                try { session?.close() } catch (_: Exception) { }
                synchronized(micLock) {
                    if (generation == micGeneration) {
                        micRecord = null
                        micSession = null
                    }
                }
            }
        }
        return true
    }

    fun setMicrophoneMuted(muted: Boolean) {
        micMuted = muted
    }

    fun stopMicrophone() {
        synchronized(micLock) { stopMicrophoneLocked() }
    }

    private fun stopMicrophoneLocked() {
        micGeneration++
        val record = micRecord
        micRecord = null
        try { record?.stop() } catch (_: Exception) { }
        val stream = micSession
        micSession = null
        try { stream?.close() } catch (_: Exception) { }
        micMuted = false
    }

    private fun openCamera(lens: String, resolution: String, fps: Int): Camera {
        val requested = resolution.split('x').mapNotNull { it.toIntOrNull() }
        val wantedW = requested.getOrNull(0) ?: 1280
        val wantedH = requested.getOrNull(1) ?: 720
        val cameraCount = Camera.getNumberOfCameras()
        var cameraId = 0
        if (lens.equals("front", ignoreCase = true)) {
            for (id in 0 until cameraCount) {
                val info = Camera.CameraInfo()
                Camera.getCameraInfo(id, info)
                if (info.facing == Camera.CameraInfo.CAMERA_FACING_FRONT) { cameraId = id; break }
            }
        } else {
            for (id in 0 until cameraCount) {
                val info = Camera.CameraInfo()
                Camera.getCameraInfo(id, info)
                if (info.facing == Camera.CameraInfo.CAMERA_FACING_BACK) { cameraId = id; break }
            }
        }
        val opened = Camera.open(cameraId)
        try {
            val params = opened.parameters
            params.previewFormat = ImageFormat.NV21
            val sizes = params.supportedPreviewSizes.orEmpty()
            val size = sizes.minByOrNull { candidate ->
                val dimensionPenalty = kotlin.math.abs(candidate.width - wantedW) + kotlin.math.abs(candidate.height - wantedH)
                val oversizePenalty = if (candidate.width > wantedW * 2 || candidate.height > wantedH * 2) 10_000 else 0
                dimensionPenalty + oversizePenalty
            }
            if (size != null) params.setPreviewSize(size.width, size.height)
            // Only request a rate the sensor supports (an unsupported one makes setParameters fail);
            // shouldSendFrame() throttles to the desktop's requested fps anyway.
            params.supportedPreviewFrameRates?.filter { it >= fps }?.minOrNull()?.let {
                try { params.setPreviewFrameRate(it) } catch (_: Exception) { }
            }
            opened.parameters = params
            return opened
        } catch (e: Exception) {
            opened.release()
            throw e
        }
    }

    private fun nv21ToJpeg(bytes: ByteArray, width: Int, height: Int, quality: Int): ByteArray? = try {
        val output = ByteArrayOutputStream()
        val image = YuvImage(bytes, ImageFormat.NV21, width, height, null)
        if (!image.compressToJpeg(Rect(0, 0, width, height), quality, output)) null else output.toByteArray()
    } catch (_: Exception) { null }

    private fun shouldSendFrame(): Boolean {
        val now = SystemClock.elapsedRealtime()
        val interval = 1_000L / cameraFps.coerceAtLeast(1)
        if (now - lastCameraFrameAt < interval) return false
        lastCameraFrameAt = now
        return true
    }

    @Volatile private var lastCameraFrameAt: Long = 0

    private fun applyTorch() {
        val active = camera ?: return
        try {
            val params = active.parameters
            val desired = if (cameraTorch) Camera.Parameters.FLASH_MODE_TORCH else Camera.Parameters.FLASH_MODE_OFF
            if (params.supportedFlashModes?.contains(desired) == true) {
                params.flashMode = desired
                active.parameters = params
            }
        } catch (_: Exception) { }
    }

    @Volatile private var phoneAudioGeneration = 0
    @Volatile private var phoneAudioRecord: AudioRecord? = null
    @Volatile private var phoneAudioSession: FrameSink? = null
    private val phoneAudioLock = Any()
    private val phoneAudioExecutor: ExecutorService = Executors.newSingleThreadExecutor()

    /**
     * Stream what the phone is playing (media, games, unknown usages) as 16-bit little-endian PCM,
     * framed like the microphone but as [FRAME_PHONE_AUDIO_PCM]. Android 10+, needs RECORD_AUDIO and a
     * live MediaProjection. Apps that opt out of capture (and calls) stay silent.
     */
    @android.annotation.TargetApi(29)
    fun startPhoneAudio(peerId: String, host: String, port: Int, projection: MediaProjection,
                        sampleRate: Int = 48_000, channels: Int = 2, sinkFactory: (() -> FrameSink)? = null): Boolean {
        if (!hasMicrophonePermission()) return false
        if (sinkFactory == null && (host.isBlank() || port !in 1..65535)) {
            onStatus("Phone audio stream has an invalid desktop address")
            return false
        }
        val generation: Int
        synchronized(phoneAudioLock) {
            stopPhoneAudioLocked()
            generation = ++phoneAudioGeneration
        }
        phoneAudioExecutor.execute {
            var record: AudioRecord? = null
            var session: FrameSink? = null
            try {
                val rate = sampleRate.coerceIn(8_000, 48_000)
                val mask = if (channels >= 2) AudioFormat.CHANNEL_IN_STEREO else AudioFormat.CHANNEL_IN_MONO
                val minBytes = AudioRecord.getMinBufferSize(rate, mask, AudioFormat.ENCODING_PCM_16BIT)
                if (minBytes <= 0) throw IllegalStateException("Audio capture is unavailable")
                session = sinkFactory?.invoke() ?: MediaSocket(appContext, peerId, host, port, deviceId)
                synchronized(phoneAudioLock) {
                    if (generation != phoneAudioGeneration) {
                        session.close()
                        return@execute
                    }
                    phoneAudioSession = session
                }
                val capture = AudioPlaybackCaptureConfiguration.Builder(projection)
                    .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
                    .addMatchingUsage(AudioAttributes.USAGE_GAME)
                    .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
                    .build()
                record = AudioRecord.Builder()
                    .setAudioFormat(AudioFormat.Builder()
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .setSampleRate(rate)
                        .setChannelMask(mask)
                        .build())
                    .setBufferSizeInBytes(maxOf(minBytes * 2, rate / 5 * (if (channels >= 2) 4 else 2)))
                    .setAudioPlaybackCaptureConfig(capture)
                    .build()
                if (record.state != AudioRecord.STATE_INITIALIZED) {
                    throw IllegalStateException("Android could not start phone audio capture")
                }
                synchronized(phoneAudioLock) {
                    if (generation != phoneAudioGeneration) {
                        record.release()
                        session.close()
                        return@execute
                    }
                    phoneAudioRecord = record
                }
                record.startRecording()
                onStatus("Phone sound playing on your desktop")
                val pcm = ByteArray(maxOf(4096, minBytes / 4).coerceAtMost(16 * 1024))
                while (generation == phoneAudioGeneration) {
                    val count = record.read(pcm, 0, pcm.size, AudioRecord.READ_BLOCKING)
                    if (count == AudioRecord.ERROR_DEAD_OBJECT || count == AudioRecord.ERROR_INVALID_OPERATION) {
                        throw IllegalStateException("Phone audio capture stopped")
                    }
                    if (count > 0) session.writeFrame(FRAME_PHONE_AUDIO_PCM, pcm.copyOf(count))
                }
            } catch (e: Exception) {
                if (generation == phoneAudioGeneration) onStatus("Phone sound stopped: ${e.message ?: e.javaClass.simpleName}")
            } finally {
                try { record?.stop() } catch (_: Exception) { }
                try { record?.release() } catch (_: Exception) { }
                try { session?.close() } catch (_: Exception) { }
                synchronized(phoneAudioLock) {
                    if (generation == phoneAudioGeneration) {
                        phoneAudioRecord = null
                        phoneAudioSession = null
                    }
                }
            }
        }
        return true
    }

    fun stopPhoneAudio() {
        synchronized(phoneAudioLock) { stopPhoneAudioLocked() }
    }

    private fun stopPhoneAudioLocked() {
        phoneAudioGeneration++
        val record = phoneAudioRecord
        phoneAudioRecord = null
        try { record?.stop() } catch (_: Exception) { }
        val stream = phoneAudioSession
        phoneAudioSession = null
        try { stream?.close() } catch (_: Exception) { }
    }

    override fun close() {
        stopCamera()
        stopMicrophone()
        stopPhoneAudio()
        phoneAudioExecutor.shutdownNow()
        cameraExecutor.shutdownNow()
        micExecutor.shutdownNow()
    }

    private class MediaSocket(
        context: Context,
        peerId: String,
        host: String,
        port: Int,
        deviceId: String,
    ) : FrameSink {
        private val socket: SSLSocket
        private val output: DataOutputStream
        private val deviceIdBytes = deviceId.toByteArray(Charsets.UTF_8)
        private val lock = Any()

        init {
            val prefs = context.getSharedPreferences("identity", Context.MODE_PRIVATE)
            val expected = prefs.getString("fp:$peerId", null)?.lowercase(Locale.ROOT)
                ?: throw CertificateException("Desktop certificate is not pinned; pair the device first")
            val trust = object : X509TrustManager {
                override fun getAcceptedIssuers(): Array<X509Certificate> = emptyArray()
                override fun checkClientTrusted(chain: Array<X509Certificate>, authType: String) = Unit
                override fun checkServerTrusted(chain: Array<X509Certificate>, authType: String) {
                    if (chain.isEmpty()) throw CertificateException("Desktop did not provide a certificate")
                    val actual = MessageDigest.getInstance("SHA-256").digest(chain[0].encoded)
                        .joinToString("") { "%02x".format(it) }
                    if (!MessageDigest.isEqual(actual.toByteArray(), expected.toByteArray())) {
                        throw CertificateException("Desktop certificate changed; refusing media stream")
                    }
                }
            }
            val contextTls = SSLContext.getInstance("TLS").apply {
                init(null, arrayOf(trust), java.security.SecureRandom())
            }
            val tcp = Socket()
            tcp.tcpNoDelay = true  // frames are flushed whole; Nagle + delayed ACK adds 40–200 ms per frame
            tcp.connect(InetSocketAddress(host, port), CONNECT_TIMEOUT_MS)
            tcp.soTimeout = HANDSHAKE_TIMEOUT_MS
            socket = contextTls.socketFactory.createSocket(tcp, host, port, true) as SSLSocket
            socket.useClientMode = true
            socket.enabledProtocols = socket.supportedProtocols
                .filter { it == "TLSv1.3" || it == "TLSv1.2" }
                .toTypedArray()
            if (socket.enabledProtocols.isEmpty()) {
                socket.close()
                throw CertificateException("TLS 1.2 or newer is unavailable")
            }
            socket.startHandshake()
            socket.soTimeout = 0
            output = DataOutputStream(BufferedOutputStream(socket.outputStream))
        }

        override fun writeFrame(kind: Int, payload: ByteArray) {
            synchronized(lock) {
                if (socket.isClosed || !socket.isConnected) throw java.io.EOFException("Media stream is closed")
                output.writeByte(kind)
                output.writeInt(deviceIdBytes.size)
                output.write(deviceIdBytes)
                output.writeInt(payload.size)
                output.write(payload)
                output.flush()
            }
        }

        override fun close() {
            try { output.close() } catch (_: Exception) { }
            try { socket.close() } catch (_: Exception) { }
        }

        companion object {
            private const val CONNECT_TIMEOUT_MS = 7_000
            private const val HANDSHAKE_TIMEOUT_MS = 8_000
        }
    }

    companion object {
        const val FRAME_VIDEO_JPEG = 0x01
        const val FRAME_AUDIO_PCM = 0x03
        const val FRAME_PHONE_AUDIO_PCM = 0x05
    }
}

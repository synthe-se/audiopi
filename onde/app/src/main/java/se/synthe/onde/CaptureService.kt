package se.synthe.onde

import android.annotation.SuppressLint
import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.graphics.drawable.Icon
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.VolumeProvider
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.media.session.MediaSession
import android.media.session.PlaybackState
import android.net.wifi.WifiManager
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.os.Process
import android.provider.Settings
import android.util.Log
import se.synthe.onde.airsend.Sender

/**
 * Captures what the phone plays (AudioPlaybackCapture, through the MediaProjection the user
 * granted) and pushes it to airsend's [Sender], which streams it to the receiver.
 *
 * While it streams, the phone's own output is muted (the capture happens before the volume,
 * so the speaker still gets everything), and a remote media session gives the volume keys
 * and the system volume panel to the receiver, as casting does.
 *
 * Switching receivers keeps the capture: only the session to the receiver is replaced, so
 * no new consent is asked and nothing on the phone is interrupted.
 */
class CaptureService : Service() {
    private var projection: MediaProjection? = null
    private var session: MediaSession? = null
    private var worker: Thread? = null
    private var wakeLock: PowerManager.WakeLock? = null
    private var wifiLock: WifiManager.WifiLock? = null

    @Volatile
    private var running = false

    /** The receiver to stream to; the worker follows it when it changes. */
    @Volatile
    private var target: Receiver? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            stopSelf()
            return START_NOT_STICKY
        }
        val receiver = intent?.receiver() ?: return START_NOT_STICKY
        if (intent.action == ACTION_SWITCH) {
            Log.i(TAG, "switch to ${receiver.name} (running: $running)")
            if (running) {
                target = receiver
                session?.let { getSystemService(NotificationManager::class.java).notify(NOTIFICATION, notification(receiver, it)) }
            }
            return START_NOT_STICKY
        }
        val code = intent.getIntExtra(EXTRA_RESULT_CODE, Activity.RESULT_CANCELED)
        val grant = intent.grant() ?: return START_NOT_STICKY

        val media = mediaSession(receiver)
        // The service must be in the foreground before the projection is taken (Android 14).
        startForeground(NOTIFICATION, notification(receiver, media), ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION)
        val mp = getSystemService(MediaProjectionManager::class.java).getMediaProjection(code, grant)
        if (mp == null) {
            Streaming.set(Status.Failed(receiver, "capture refused"))
            stopSelf()
            return START_NOT_STICKY
        }
        mp.registerCallback(object : MediaProjection.Callback() {
            override fun onStop() = stopSelf()
        }, null)
        projection = mp
        wakeLock = getSystemService(PowerManager::class.java)
            .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "onde:capture")
            .apply { acquire() }
        // Wi-Fi out of power saving while it streams: a packet held back for the radio's
        // next wake-up is a hole in the sound at 0.3 s of latency.
        wifiLock = applicationContext.getSystemService(WifiManager::class.java)
            .createWifiLock(WifiManager.WIFI_MODE_FULL_LOW_LATENCY, "onde:stream")
            .apply { acquire() }
        running = true
        target = receiver
        worker = Thread({ stream(mp) }, "airsend").apply { start() }
        return START_NOT_STICKY
    }

    @SuppressLint("MissingPermission") // RECORD_AUDIO is granted before the service starts
    private fun stream(mp: MediaProjection) {
        // The capture's thread, at the priority of the audio it carries.
        Process.setThreadPriority(Process.THREAD_PRIORITY_AUDIO)
        val capture = AudioPlaybackCaptureConfiguration.Builder(mp)
            .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
            .addMatchingUsage(AudioAttributes.USAGE_GAME)
            .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
            .build()
        val min = AudioRecord.getMinBufferSize(RATE, AudioFormat.CHANNEL_IN_STEREO, AudioFormat.ENCODING_PCM_16BIT)
        val record = AudioRecord.Builder()
            .setAudioFormat(
                AudioFormat.Builder()
                    .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                    .setSampleRate(RATE)
                    .setChannelMask(AudioFormat.CHANNEL_IN_STEREO)
                    .build(),
            )
            .setBufferSizeInBytes(maxOf(min, CHUNK * 2 * 4))
            .setAudioPlaybackCaptureConfig(capture)
            .build()
        var current: Receiver? = null
        var sender: Sender? = null
        var latency = 0
        try {
            record.startRecording()
            val buf = ShortArray(CHUNK)
            while (running) {
                val wanted = target
                // A new latency for the same receiver: a new session, the same way as a switch.
                if (wanted != null && wanted == current && Streaming.latencyFor(wanted) != latency) current = null
                if (wanted != null && wanted != current) {
                    latency = Streaming.latencyFor(wanted)
                    // A new receiver: the capture goes on, only the session is replaced. If
                    // it refuses, back to the one before.
                    val previous = current
                    sender?.close()
                    Streaming.sender = null
                    sender = connect(wanted)
                    current = wanted
                    if (sender == null && previous != null) {
                        val reason = (Streaming.status.value as? Status.Failed)?.message
                        Streaming.notice(getString(R.string.switch_failed, wanted.name, reason ?: "?"))
                        target = previous
                        current = previous
                        sender = connect(previous)
                    }
                    if (sender == null) break
                }
                val n = record.read(buf, 0, buf.size)
                when {
                    n == buf.size -> sender?.push(buf)
                    n > 0 -> sender?.push(buf.copyOf(n))
                    n < 0 -> error("AudioRecord.read: $n")
                }
            }
            if (Streaming.status.value is Status.Playing) Streaming.set(Status.Idle)
        } catch (e: Exception) {
            current?.let { Streaming.set(Status.Failed(it, e.message ?: e.javaClass.simpleName)) }
        } finally {
            Streaming.sender = null
            sender?.close()
            record.release()
            LocalOutput.restore(this)
            if (running) stopSelf()
        }
    }

    /** Opens a session with [receiver]; null (and the status says why) if it fails. */
    private fun connect(receiver: Receiver): Sender? {
        Log.i(TAG, "connecting to ${receiver.name} at ${receiver.host}:${receiver.port}")
        Streaming.set(Status.Connecting(receiver))
        return try {
            val latency = Streaming.latencyFor(receiver)
            Sender(
                receiver.host,
                receiver.port.toUShort(),
                deviceName(),
                Streaming.airplayDb(Streaming.volume.value),
                latency.toUInt(),
            ).also {
                Log.i(TAG, "playing on ${it.receiverName()}, $latency ms behind")
                Streaming.sender = it
                LocalOutput.mute(this)
                Streaming.setOnboarded(this)
                Streaming.set(Status.Playing(receiver))
                if (Streaming.notice.value?.contains(receiver.name) == true) Streaming.notice(null)
            }
        } catch (e: Exception) {
            Log.w(TAG, "${receiver.name}: $e")
            Streaming.set(Status.Failed(receiver, e.message ?: e.javaClass.simpleName))
            null
        }
    }

    override fun onDestroy() {
        running = false
        worker?.join(2000)
        projection?.stop()
        session?.release()
        Streaming.onVolume = null
        LocalOutput.restore(this)
        wakeLock?.takeIf { it.isHeld }?.release()
        wifiLock?.takeIf { it.isHeld }?.release()
        if (Streaming.status.value !is Status.Failed) Streaming.set(Status.Idle)
        super.onDestroy()
    }

    /** A remote-playback session: the volume keys and panel drive the receiver. */
    private fun mediaSession(receiver: Receiver): MediaSession {
        val volume = object : VolumeProvider(VOLUME_CONTROL_ABSOLUTE, Streaming.STEPS, Streaming.volume.value) {
            override fun onSetVolumeTo(volume: Int) = Streaming.setVolume(volume)
            override fun onAdjustVolume(direction: Int) = Streaming.setVolume(Streaming.volume.value + direction)
        }
        Streaming.onVolume = { volume.currentVolume = it }
        return MediaSession(this, "onde").apply {
            setPlaybackToRemote(volume)
            setPlaybackState(
                PlaybackState.Builder()
                    .setState(PlaybackState.STATE_PLAYING, PlaybackState.PLAYBACK_POSITION_UNKNOWN, 1f)
                    .setActions(PlaybackState.ACTION_STOP)
                    .build(),
            )
            setCallback(object : MediaSession.Callback() {
                override fun onStop() = stopSelf()
            })
            isActive = true
            session = this
        }
    }

    private fun deviceName(): String =
        Settings.Global.getString(contentResolver, Settings.Global.DEVICE_NAME) ?: Build.MODEL

    private fun notification(receiver: Receiver, media: MediaSession): Notification {
        getSystemService(NotificationManager::class.java).createNotificationChannel(
            NotificationChannel(CHANNEL, getString(R.string.streaming_channel), NotificationManager.IMPORTANCE_LOW),
        )
        val stop = PendingIntent.getService(
            this, 0, Intent(this, CaptureService::class.java).setAction(ACTION_STOP), PendingIntent.FLAG_IMMUTABLE,
        )
        val open = PendingIntent.getActivity(this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE)
        return Notification.Builder(this, CHANNEL)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle(receiver.name)
            .setContentText(getString(R.string.notification_text, receiver.name))
            .setContentIntent(open)
            .addAction(Notification.Action.Builder(Icon.createWithResource(this, R.drawable.ic_stop), getString(R.string.stop), stop).build())
            .setStyle(Notification.MediaStyle().setMediaSession(media.sessionToken).setShowActionsInCompactView(0))
            .setOngoing(true)
            .build()
    }

    companion object {
        private const val TAG = "onde"
        /** AirPlay realtime audio: 44.1 kHz stereo 16-bit. */
        private const val RATE = 44_100
        /** Samples per read: four AirPlay packets (≈ 32 ms). */
        private const val CHUNK = 352 * 2 * 4
        private const val CHANNEL = "streaming"
        private const val NOTIFICATION = 1
        private const val ACTION_STOP = "se.synthe.onde.STOP"
        private const val ACTION_SWITCH = "se.synthe.onde.SWITCH"
        private const val EXTRA_RESULT_CODE = "code"
        private const val EXTRA_RESULT_DATA = "data"
        private const val EXTRA_NAME = "name"
        private const val EXTRA_HOST = "host"
        private const val EXTRA_PORT = "port"
        private const val EXTRA_MODEL = "model"

        fun start(context: Context, receiver: Receiver, resultCode: Int, data: Intent) {
            val intent = Intent(context, CaptureService::class.java)
                .putExtra(EXTRA_RESULT_CODE, resultCode)
                .putExtra(EXTRA_RESULT_DATA, data)
                .putExtra(EXTRA_NAME, receiver.name)
                .putExtra(EXTRA_HOST, receiver.host)
                .putExtra(EXTRA_PORT, receiver.port)
                .putExtra(EXTRA_MODEL, receiver.model)
            context.startForegroundService(intent)
        }

        /** Moves a running stream to [receiver], keeping the capture. */
        fun switchTo(context: Context, receiver: Receiver) {
            val intent = Intent(context, CaptureService::class.java)
                .setAction(ACTION_SWITCH)
                .putExtra(EXTRA_NAME, receiver.name)
                .putExtra(EXTRA_HOST, receiver.host)
                .putExtra(EXTRA_PORT, receiver.port)
                .putExtra(EXTRA_MODEL, receiver.model)
            context.startService(intent)
        }

        fun stop(context: Context) {
            context.startService(Intent(context, CaptureService::class.java).setAction(ACTION_STOP))
        }

        private fun Intent.receiver(): Receiver? {
            val name = getStringExtra(EXTRA_NAME) ?: return null
            val host = getStringExtra(EXTRA_HOST) ?: return null
            return Receiver(name, host, getIntExtra(EXTRA_PORT, 7000), getStringExtra(EXTRA_MODEL))
        }

        private fun Intent.grant(): Intent? =
            if (Build.VERSION.SDK_INT >= 33) getParcelableExtra(EXTRA_RESULT_DATA, Intent::class.java)
            else @Suppress("DEPRECATION") getParcelableExtra(EXTRA_RESULT_DATA)
    }
}

/**
 * The device's own sound while streaming: silenced, and given back after. What to give back
 * is kept on disk, so that a crash, a kill or an update still gives it back at the next start.
 *
 * Phones: the media volume goes to zero. Android TV sends the remote's volume keys to the TV
 * over HDMI-CEC, where no app sees them; with CEC volume control off (Onde turns it off while
 * streaming when allowed to write secure settings, or the user did) they move the device's
 * own media volume instead. So the stream is muted at mid volume, each move of the index
 * becomes a move of the speaker's volume, and the index goes back to the middle.
 */
object LocalOutput {
    private const val PREFS = "local-output"
    private const val SAVED = "music-volume"
    private const val SAVED_CEC = "cec-volume-control"
    private const val CEC = "hdmi_control_volume_control_enabled"
    private const val NO_VALUE = "-"

    // AudioManager's broadcasts and extras (hidden constants, stable strings)
    private const val VOLUME_CHANGED = "android.media.VOLUME_CHANGED_ACTION"
    private const val MUTE_CHANGED = "android.media.STREAM_MUTE_CHANGED_ACTION"
    private const val EXTRA_STREAM = "android.media.EXTRA_VOLUME_STREAM_TYPE"
    private const val EXTRA_VALUE = "android.media.EXTRA_VOLUME_STREAM_VALUE"
    private const val EXTRA_MUTED = "android.media.EXTRA_STREAM_VOLUME_MUTED"

    /** The most a burst of key presses moves the index before it is put back. */
    private const val MAX_KEY_STEPS = 3


    /** A box step is two of the speaker's: the remote crosses the range in 15 presses. */
    private const val SPEAKER_STEPS_PER_KEY = 2

    private var keys: android.content.BroadcastReceiver? = null

    fun mute(context: Context) {
        val prefs = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        val audio = context.getSystemService(AudioManager::class.java)
        if (!prefs.contains(SAVED)) {
            prefs.edit().putInt(SAVED, audio.getStreamVolume(AudioManager.STREAM_MUSIC)).commit()
        }
        if (keys == null && remoteKeys(context, prefs)) {
            follow(context.applicationContext, audio)
        } else if (keys == null) {
            audio.setStreamVolume(AudioManager.STREAM_MUSIC, 0, 0)
        }
    }

    fun restore(context: Context) {
        val prefs = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        keys?.let {
            try {
                context.applicationContext.unregisterReceiver(it)
            } catch (_: IllegalArgumentException) {
                // Registered by a process that is gone.
            }
            keys = null
        }
        val audio = context.getSystemService(AudioManager::class.java)
        if (prefs.contains(SAVED)) {
            audio.adjustStreamVolume(AudioManager.STREAM_MUSIC, AudioManager.ADJUST_UNMUTE, 0)
            audio.setStreamVolume(AudioManager.STREAM_MUSIC, prefs.getInt(SAVED, 0), 0)
        }
        prefs.getString(SAVED_CEC, null)?.let { cec ->
            try {
                android.provider.Settings.Global.putString(context.contentResolver, CEC, cec.takeIf { it != NO_VALUE })
            } catch (_: SecurityException) {
                // The permission was revoked meanwhile: nothing to give back with.
            }
        }
        prefs.edit().remove(SAVED).remove(SAVED_CEC).commit()
    }

    /** Whether the remote's keys can reach the device's volume: a TV, CEC volume control off. */
    private fun remoteKeys(context: Context, prefs: android.content.SharedPreferences): Boolean {
        val ui = context.getSystemService(android.app.UiModeManager::class.java)
        if (ui.currentModeType != android.content.res.Configuration.UI_MODE_TYPE_TELEVISION) return false
        val r = context.contentResolver
        val cec = android.provider.Settings.Global.getString(r, CEC)
        if (cec == "0") return true
        val allowed = context.checkSelfPermission(android.Manifest.permission.WRITE_SECURE_SETTINGS) ==
            android.content.pm.PackageManager.PERMISSION_GRANTED
        if (!allowed) return false
        prefs.edit().putString(SAVED_CEC, cec ?: NO_VALUE).commit()
        return runCatching { android.provider.Settings.Global.putString(r, CEC, "0") }.getOrDefault(false)
    }

    private fun follow(context: Context, audio: AudioManager) {
        val stream = AudioManager.STREAM_MUSIC
        val middle = (audio.getStreamMaxVolume(stream) + audio.getStreamMinVolume(stream)) / 2
        audio.setStreamVolume(stream, middle, 0)
        audio.adjustStreamVolume(stream, AudioManager.ADJUST_MUTE, 0)
        val receiver = object : android.content.BroadcastReceiver() {
            override fun onReceive(c: Context, intent: Intent) {
                if (intent.getIntExtra(EXTRA_STREAM, -1) != stream) return
                when (intent.action) {
                    VOLUME_CHANGED -> {
                        // A key moves the index a step or two from the middle; our own resets
                        // land on it, and muting announces 0.
                        val value = intent.getIntExtra(EXTRA_VALUE, middle)
                        if (value == middle || kotlin.math.abs(value - middle) > MAX_KEY_STEPS) return
                        Log.d("onde", "remote volume key: ${value - middle}")
                        Streaming.setVolume(Streaming.volume.value + (value - middle) * SPEAKER_STEPS_PER_KEY)
                        audio.setStreamVolume(stream, middle, 0)
                        audio.adjustStreamVolume(stream, AudioManager.ADJUST_MUTE, 0)
                    }
                    // Our own reset unmutes, and so does a raise: the device stays silent. (The
                    // mute key cannot be told apart from those: it does nothing to the speaker.)
                    MUTE_CHANGED -> if (!intent.getBooleanExtra(EXTRA_MUTED, true)) {
                        audio.adjustStreamVolume(stream, AudioManager.ADJUST_MUTE, 0)
                    }
                }
            }
        }
        val filter = android.content.IntentFilter().apply {
            addAction(VOLUME_CHANGED)
            addAction(MUTE_CHANGED)
        }
        if (android.os.Build.VERSION.SDK_INT >= 33) {
            context.registerReceiver(receiver, filter, Context.RECEIVER_NOT_EXPORTED)
        } else {
            context.registerReceiver(receiver, filter)
        }
        keys = receiver
    }
}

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
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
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
        running = true
        target = receiver
        worker = Thread({ stream(mp) }, "airsend").apply { start() }
        return START_NOT_STICKY
    }

    @SuppressLint("MissingPermission") // RECORD_AUDIO is granted before the service starts
    private fun stream(mp: MediaProjection) {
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
 * The phone's media volume, set to zero while streaming and put back after. The level to
 * restore is kept on disk, so that a crash or a kill still gives it back at the next start.
 */
object LocalOutput {
    private const val PREFS = "local-output"
    private const val SAVED = "music-volume"

    fun mute(context: Context) {
        val prefs = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        val audio = context.getSystemService(AudioManager::class.java)
        if (!prefs.contains(SAVED)) {
            prefs.edit().putInt(SAVED, audio.getStreamVolume(AudioManager.STREAM_MUSIC)).commit()
        }
        audio.setStreamVolume(AudioManager.STREAM_MUSIC, 0, 0)
    }

    fun restore(context: Context) {
        val prefs = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        if (!prefs.contains(SAVED)) return
        val audio = context.getSystemService(AudioManager::class.java)
        audio.setStreamVolume(AudioManager.STREAM_MUSIC, prefs.getInt(SAVED, 0), 0)
        prefs.edit().remove(SAVED).commit()
    }
}

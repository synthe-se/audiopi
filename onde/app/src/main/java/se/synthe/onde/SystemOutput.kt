package se.synthe.onde

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.graphics.drawable.Icon
import android.media.AudioAttributes
import android.media.AudioDeviceInfo
import android.media.AudioManager
import android.net.LocalSocket
import android.net.LocalSocketAddress
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.provider.Settings
import android.util.Log
import java.io.IOException
import java.lang.reflect.InvocationTargetException
import java.lang.reflect.Proxy
import java.util.concurrent.Executor
import java.util.concurrent.Executors
import kotlin.math.roundToInt

/**
 * The speaker as an output of the device itself, where the device offers it: its sound service has an AirPlay output,
 * fed to a sender beside it (audiopi's airsink), and Onde is allowed to route the sound. Nothing is captured then: Onde
 * says which speaker, Android sends it everything it plays, knows how late the speaker is and keeps the picture with
 * the sound, and the remote's volume keys reach the speaker as they reach a television over HDMI.
 *
 * A phone has none of this, and Onde captures there ([CaptureService]).
 */
object SystemOutput {
    private const val ROUTING = "android.permission.MODIFY_AUDIO_ROUTING"

    /** Only a device built for it grants this: the permission belongs to its system. */
    fun available(context: Context): Boolean = context.checkSelfPermission(ROUTING) == PackageManager.PERMISSION_GRANTED

    fun play(context: Context, receiver: Receiver) = OutputService.start(context, receiver)

    fun stop(context: Context) = OutputService.stop(context)

    /** A speaker that played before Onde was closed still plays: say so, and take its volume back in hand. */
    fun resume(context: Context) = OutputService.resume(context)
}

/** airsink's control socket: a line each way. Blocking: never from the main thread. */
private object Airsink {
    private const val SOCKET = "airplay_control"

    /** What airsink says of its speaker. */
    sealed interface State {
        data object Idle : State
        data object Gone : State
        data class Open(val latencyMs: Int, val name: String) : State
    }

    /** The answer without its "ok", or the reason of a refusal as an exception. */
    @Throws(IOException::class)
    private fun ask(request: String): String = LocalSocket().use { socket ->
        socket.connect(LocalSocketAddress(SOCKET, LocalSocketAddress.Namespace.RESERVED))
        socket.outputStream.write("$request\n".toByteArray())
        val reply = socket.inputStream.bufferedReader().readLine() ?: throw IOException("no answer")
        if (reply != "ok" && !reply.startsWith("ok ")) throw IOException(reply.removePrefix("error "))
        reply.removePrefix("ok").trim()
    }

    /** Pairs with the speaker and feeds it from now on; [name] is what the speaker is told of us. */
    @Throws(IOException::class)
    fun open(host: String, port: Int, latencyMs: Int, name: String) {
        // One line: a name on several would be read as several requests.
        ask("open $host:$port $latencyMs ${name.replace('\n', ' ')}")
    }

    @Throws(IOException::class)
    fun close() {
        ask("close")
    }

    /** The speaker's own volume: −30 (quietest) … 0 dB, or null for silence. */
    @Throws(IOException::class)
    fun volume(db: Float?) {
        ask("volume ${db ?: "off"}")
    }

    @Throws(IOException::class)
    fun state(): State {
        val words = ask("status").split(' ', limit = 3)
        return when (words[0]) {
            "open" -> State.Open(words.getOrNull(1)?.toIntOrNull() ?: 0, words.getOrElse(2) { "" })
            "gone" -> State.Gone
            else -> State.Idle
        }
    }
}

/**
 * The speaker as Android sees it: a device on the network, of the sound service's AirPlay output. Android is told when
 * it comes and goes, as it is for a headset; that media go there while it is here; and that its volume is the
 * speaker's own, so the sound is sent whole and each change of volume is passed on.
 *
 * These calls are the system's (`@SystemApi`): they are not in the SDK an application is built with, hence the
 * reflection, and they do nothing without the permission [SystemOutput.available] checks.
 */
private object Routing {
    private const val TAG = "onde"

    /** AirPlay's volume: from this many decibels, the quietest, to 0. */
    private const val QUIETEST_DB = -30f

    /** `AudioManager.DEVICE_VOLUME_BEHAVIOR_VARIABLE`: the volume Android applies itself, as before. */
    private const val VOLUME_VARIABLE = 0

    /** `AudioDeviceAttributes.ROLE_OUTPUT` */
    private const val ROLE_OUTPUT = 2

    private val int = Int::class.javaPrimitiveType!!
    private val boolean = Boolean::class.javaPrimitiveType!!
    private val deviceClass = Class.forName("android.media.AudioDeviceAttributes")

    /**
     * One speaker at a time, so one device. Android wants the address of a device on the network in the form of an IPv4
     * one, and refuses the device otherwise; the unspecified address names no host. Which speaker it is, airsink knows.
     */
    private val device: Any = deviceClass.getConstructor(int, int, String::class.java).newInstance(ROLE_OUTPUT, AudioDeviceInfo.TYPE_IP, "0.0.0.0")

    private val media = AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_MEDIA).build()

    /** A change of volume is a round trip to the speaker: never on the thread that tells of it. */
    private val toSpeaker = Executors.newSingleThreadExecutor { Thread(it, "speaker-volume") }

    private val volumeInfo = Class.forName("android.media.VolumeInfo")
    private val volumeManager = Class.forName("android.media.AudioDeviceVolumeManager")
    private val volumeListener = Class.forName("android.media.AudioDeviceVolumeManager\$OnAudioDeviceVolumeChangedListener")
    private val strategyClass = Class.forName("android.media.audiopolicy.AudioProductStrategy")

    /** A system call by its name; what it throws comes out as itself. */
    private fun call(target: Any?, type: Class<*>, name: String, types: Array<Class<*>>, vararg args: Any?): Any? = try {
        type.getMethod(name, *types).invoke(target, *args)
    } catch (e: InvocationTargetException) {
        throw e.cause ?: e
    }

    /** Android's steps on the speaker's scale: the lowest step is silence, which AirPlay's volume does not have. */
    fun decibels(index: Int, max: Int, muted: Boolean): Float? =
        if (muted || index <= 0 || max <= 0) null else QUIETEST_DB * (1f - index.toFloat() / max)

    /** Android's volume, as it is told to us, to the speaker and to Onde's own slider. */
    private fun apply(index: Int, max: Int, muted: Boolean) {
        Streaming.shown(if (muted || max <= 0) 0 else (index.toFloat() * Streaming.STEPS / max).roundToInt())
        try {
            Airsink.volume(decibels(index, max, muted))
        } catch (e: IOException) {
            Log.w(TAG, "the speaker did not take its volume: $e")
        }
    }

    /** The first media strategy: what films, music and games play with. */
    private fun strategy(): Any? {
        val all = call(null, AudioManager::class.java, "getAudioProductStrategies", emptyArray()) as List<*>
        return all.firstOrNull {
            call(it, strategyClass, "supportsAudioAttributes", arrayOf(AudioAttributes::class.java), media) == true
        }
    }

    private fun connected(audio: AudioManager, state: Int) {
        call(audio, AudioManager::class.java, "setWiredDeviceConnectionState", arrayOf(deviceClass, int), device, state)
    }

    /** The speaker's volume follows Android's from now on, starting where Android's stands. Asked again harms nothing. */
    fun followVolume(context: Context) {
        val audio = context.getSystemService(AudioManager::class.java)
        val stream = AudioManager.STREAM_MUSIC
        val max = audio.getStreamMaxVolume(stream)
        val index = audio.getStreamVolume(stream)
        val muted = audio.isStreamMute(stream)
        val builder = Class.forName("android.media.VolumeInfo\$Builder")
        var info = builder.getConstructor(int).newInstance(stream)
        info = call(info, builder, "setMinVolumeIndex", arrayOf(int), 0)
        info = call(info, builder, "setMaxVolumeIndex", arrayOf(int), max)
        info = call(info, builder, "setVolumeIndex", arrayOf(int), index)
        info = call(info, builder, "setMuted", arrayOf(boolean), muted)
        val now = call(info, builder, "build", emptyArray())
        // Both of the listener's calls give the device, then the volume it now has.
        val listener = Proxy.newProxyInstance(volumeListener.classLoader, arrayOf(volumeListener)) { self, method, args ->
            when (method.name) {
                "onAudioDeviceVolumeChanged", "onAudioDeviceVolumeAdjusted" -> {
                    val vol = args!![1]
                    apply(
                        call(vol, volumeInfo, "getVolumeIndex", emptyArray()) as Int,
                        call(vol, volumeInfo, "getMaxVolumeIndex", emptyArray()) as Int,
                        call(vol, volumeInfo, "isMuted", emptyArray()) as Boolean,
                    )
                    null
                }
                "equals" -> self === args?.get(0)
                "hashCode" -> System.identityHashCode(self)
                else -> "onde's volume listener"
            }
        }
        val manager = volumeManager.getConstructor(Context::class.java).newInstance(context.applicationContext)
        call(
            manager, volumeManager, "setDeviceAbsoluteVolumeBehavior",
            arrayOf(deviceClass, volumeInfo, Executor::class.java, volumeListener),
            device, now, toSpeaker, listener,
        )
        // Onde's slider and the remote's keys are the same volume: Android's.
        Streaming.system = { step -> audio.setStreamVolume(stream, (step.toFloat() * max / Streaming.STEPS).roundToInt(), 0) }
        toSpeaker.execute { apply(index, max, muted) }
    }

    fun connect(context: Context) {
        val audio = context.getSystemService(AudioManager::class.java)
        connected(audio, 1)
        followVolume(context)
        strategy()?.let {
            call(audio, AudioManager::class.java, "setPreferredDeviceForStrategy", arrayOf(strategyClass, deviceClass), it, device)
        }
    }

    fun disconnect(context: Context) {
        val audio = context.getSystemService(AudioManager::class.java)
        Streaming.system = null
        strategy()?.let { call(audio, AudioManager::class.java, "removePreferredDeviceForStrategy", arrayOf(strategyClass), it) }
        call(audio, AudioManager::class.java, "setDeviceVolumeBehavior", arrayOf(deviceClass, int), device, VOLUME_VARIABLE)
        connected(audio, 0)
    }
}

/**
 * Runs while a speaker plays: Android keeps Onde alive for it, so that the volume keeps reaching the speaker. A speaker
 * may be unplugged without a word: airsink then says it is gone, and the sound must come back to the device instead
 * of going nowhere. Nothing tells us, so the question is asked again.
 */
class OutputService : Service() {
    private val thread = HandlerThread("output").apply { start() }
    private val handler = Handler(thread.looper)

    /** The speaker that plays, and the latency it was opened with. */
    private var playing: Receiver? = null
    private var latency = 0

    private val check = object : Runnable {
        override fun run() {
            val receiver = playing ?: return
            val open = try {
                Airsink.state() is Airsink.State.Open
            } catch (e: IOException) {
                Log.w(TAG, "airsink does not answer: $e")
                false
            }
            when {
                !open -> {
                    Log.i(TAG, "${receiver.name} left: the sound comes back to the device")
                    leave()
                    Streaming.set(Status.Idle)
                    stopSelf()
                }
                // A new latency for the same speaker: a new session, the same way as a switch.
                Streaming.latencyFor(receiver) != latency -> open(receiver)
                else -> handler.postDelayed(this, EVERY_MS)
            }
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when {
            intent?.action == ACTION_STOP -> handler.post {
                leave()
                Streaming.set(Status.Idle)
                stopSelf()
            }
            // Asked by the screen as Onde opens, or by Android after it ended this process: the speaker may still play.
            intent == null || intent.action == ACTION_RESUME -> handler.post(::resume)
            else -> {
                val receiver = intent.receiver() ?: return START_NOT_STICKY
                foreground(receiver.name)
                handler.post { open(receiver) }
            }
        }
        return START_STICKY
    }

    /**
     * Android may refuse this to a process it has just started again by itself: the speaker plays on all the same, and
     * the next opening of Onde asks again.
     */
    private fun foreground(name: String) {
        try {
            startForeground(NOTIFICATION, notification(name), ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK)
        } catch (e: IllegalStateException) {
            Log.w(TAG, "not in the foreground: $e")
        }
    }

    /** Pairs with [receiver] and gives it the device's sound. If it refuses, the speaker before it plays on. */
    private fun open(receiver: Receiver) {
        handler.removeCallbacks(check)
        val previous = playing
        Streaming.set(Status.Connecting(receiver))
        val wanted = Streaming.latencyFor(receiver)
        try {
            Airsink.open(receiver.host, receiver.port, wanted, deviceName())
            Routing.connect(this)
            playing = receiver
            latency = wanted
            remember(receiver)
            Streaming.setOnboarded(this)
            Streaming.set(Status.Playing(receiver))
            if (Streaming.notice.value?.contains(receiver.name) == true) Streaming.notice(null)
            getSystemService(NotificationManager::class.java).notify(NOTIFICATION, notification(receiver.name))
            handler.postDelayed(check, EVERY_MS)
        } catch (e: Exception) {
            Log.w(TAG, "${receiver.name}: $e")
            val reason = e.message ?: e.javaClass.simpleName
            // airsink drops the speaker it had before it tries the new one: the one before is asked for again.
            if (previous != null && previous != receiver) {
                Streaming.notice(getString(R.string.switch_failed, receiver.name, reason))
                open(previous)
            } else {
                leave()
                Streaming.set(Status.Failed(receiver, reason))
                stopSelf()
            }
        }
    }

    /** What airsink still plays is shown as playing, and its volume followed again. */
    private fun resume() {
        if (playing != null) return
        val state = try {
            Airsink.state()
        } catch (e: IOException) {
            Log.w(TAG, "airsink does not answer: $e")
            Airsink.State.Idle
        }
        if (state !is Airsink.State.Open) {
            // Nothing plays: whatever Android was told before must not send the sound nowhere.
            leave()
            stopSelf()
            return
        }
        // The speaker Onde asked for last, if it is the one that plays; else only its name is known.
        val receiver = remembered()?.takeIf { it.name == state.name } ?: Receiver(state.name, "", 0)
        foreground(receiver.name)
        try {
            Routing.connect(this)
        } catch (e: Exception) {
            Log.w(TAG, "the sound could not be routed: $e")
        }
        playing = receiver
        latency = Streaming.latencyFor(receiver)
        Streaming.set(Status.Playing(receiver))
        handler.postDelayed(check, EVERY_MS)
    }

    /** The sound back to the device, and the speaker let go. */
    private fun leave() {
        handler.removeCallbacks(check)
        playing = null
        try {
            Routing.disconnect(this)
        } catch (e: Exception) {
            Log.w(TAG, "the sound could not be given back: $e")
        }
        try {
            Airsink.close()
        } catch (e: IOException) {
            Log.w(TAG, "airsink does not answer: $e")
        }
    }

    override fun onDestroy() {
        thread.quitSafely()
        super.onDestroy()
    }

    /** The speaker that plays, kept for [resume]: the screen marks the one it was told, found again on the network. */
    private fun remember(receiver: Receiver) {
        getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit()
            .putString(EXTRA_NAME, receiver.name)
            .putString(EXTRA_HOST, receiver.host)
            .putInt(EXTRA_PORT, receiver.port)
            .putString(EXTRA_MODEL, receiver.model)
            .apply()
    }

    private fun remembered(): Receiver? {
        val prefs = getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        val name = prefs.getString(EXTRA_NAME, null) ?: return null
        val host = prefs.getString(EXTRA_HOST, null) ?: return null
        return Receiver(name, host, prefs.getInt(EXTRA_PORT, 7000), prefs.getString(EXTRA_MODEL, null))
    }

    private fun deviceName(): String =
        Settings.Global.getString(contentResolver, Settings.Global.DEVICE_NAME) ?: Build.MODEL

    private fun notification(name: String): Notification {
        getSystemService(NotificationManager::class.java).createNotificationChannel(
            NotificationChannel(CHANNEL, getString(R.string.streaming_channel), NotificationManager.IMPORTANCE_LOW),
        )
        val stop = PendingIntent.getService(
            this, 0, Intent(this, OutputService::class.java).setAction(ACTION_STOP), PendingIntent.FLAG_IMMUTABLE,
        )
        val open = PendingIntent.getActivity(this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE)
        return Notification.Builder(this, CHANNEL)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle(name)
            .setContentText(getString(R.string.notification_text, name))
            .setContentIntent(open)
            .addAction(Notification.Action.Builder(Icon.createWithResource(this, R.drawable.ic_stop), getString(R.string.stop), stop).build())
            .setOngoing(true)
            .build()
    }

    companion object {
        private const val TAG = "onde"
        private const val CHANNEL = "streaming"
        private const val PREFS = "system-output"
        private const val NOTIFICATION = 2
        private const val ACTION_STOP = "se.synthe.onde.OUTPUT_STOP"
        private const val ACTION_RESUME = "se.synthe.onde.OUTPUT_RESUME"
        private const val EXTRA_NAME = "name"
        private const val EXTRA_HOST = "host"
        private const val EXTRA_PORT = "port"
        private const val EXTRA_MODEL = "model"

        /** A speaker gone is silence until this passes: short enough to bear, long enough to cost nothing. */
        private const val EVERY_MS = 5_000L

        fun start(context: Context, receiver: Receiver) {
            val intent = Intent(context, OutputService::class.java)
                .putExtra(EXTRA_NAME, receiver.name)
                .putExtra(EXTRA_HOST, receiver.host)
                .putExtra(EXTRA_PORT, receiver.port)
                .putExtra(EXTRA_MODEL, receiver.model)
            context.startForegroundService(intent)
        }

        fun stop(context: Context) {
            context.startService(Intent(context, OutputService::class.java).setAction(ACTION_STOP))
        }

        fun resume(context: Context) {
            context.startService(Intent(context, OutputService::class.java).setAction(ACTION_RESUME))
        }

        private fun Intent.receiver(): Receiver? {
            val name = getStringExtra(EXTRA_NAME) ?: return null
            val host = getStringExtra(EXTRA_HOST) ?: return null
            return Receiver(name, host, getIntExtra(EXTRA_PORT, 7000), getStringExtra(EXTRA_MODEL))
        }
    }
}

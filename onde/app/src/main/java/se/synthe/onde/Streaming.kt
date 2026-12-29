package se.synthe.onde

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import se.synthe.onde.airsend.Sender

/** A receiver found on the network; [model] from its mDNS TXT record ("aird" for ours). */
data class Receiver(val name: String, val host: String, val port: Int, val model: String? = null) {
    /** aird plays whatever latency it is told; Apple's receivers want their own two seconds. */
    val ours: Boolean get() = model == "aird"
}

/** Where streaming stands. */
sealed interface Status {
    data object Idle : Status
    data class Connecting(val receiver: Receiver) : Status
    data class Playing(val receiver: Receiver) : Status
    data class Failed(val receiver: Receiver, val message: String) : Status
}

/** The state the activity shows and the capture service drives. */
object Streaming {
    /** Volume steps, as the phone's volume keys and the slider count them. */
    const val STEPS = 30

    private val _status = MutableStateFlow<Status>(Status.Idle)
    val status: StateFlow<Status> = _status.asStateFlow()

    /** 0 (silent) … [STEPS]. */
    private val _volume = MutableStateFlow(STEPS / 2)
    val volume: StateFlow<Int> = _volume.asStateFlow()

    /** The latencies offered (ms): 0.3 s is near real time on a good Wi-Fi. */
    val LATENCIES = listOf(300, 500, 1000, 2000)
    private const val APPLE_LATENCY = 2000
    private const val PREFS = "settings"
    private const val LATENCY = "latency-ms"

    private val _latency = MutableStateFlow(LATENCIES.first())
    val latency: StateFlow<Int> = _latency.asStateFlow()

    private const val ONBOARDED = "onboarded"

    /** Whether the user has streamed once: the capture note is shown until then. */
    private val _onboarded = MutableStateFlow(false)
    val onboarded: StateFlow<Boolean> = _onboarded.asStateFlow()

    fun load(context: android.content.Context) {
        val prefs = context.getSharedPreferences(PREFS, android.content.Context.MODE_PRIVATE)
        val saved = prefs.getInt(LATENCY, LATENCIES.first())
        _latency.value = saved.takeIf { it in LATENCIES } ?: LATENCIES.first()
        _onboarded.value = prefs.getBoolean(ONBOARDED, false)
    }

    fun setOnboarded(context: android.content.Context) {
        if (_onboarded.value) return
        _onboarded.value = true
        context.getSharedPreferences(PREFS, android.content.Context.MODE_PRIVATE).edit().putBoolean(ONBOARDED, true).apply()
    }

    fun setLatency(context: android.content.Context, ms: Int) {
        _latency.value = ms
        context.getSharedPreferences(PREFS, android.content.Context.MODE_PRIVATE).edit().putInt(LATENCY, ms).apply()
    }

    /** The latency a session with [receiver] gets. */
    fun latencyFor(receiver: Receiver): Int = if (receiver.ours) _latency.value else APPLE_LATENCY

    /** Why the last switch did not happen, shown until the next one succeeds. */
    private val _notice = MutableStateFlow<String?>(null)
    val notice: StateFlow<String?> = _notice.asStateFlow()

    @Volatile
    internal var sender: Sender? = null

    internal fun notice(text: String?) {
        _notice.value = text
    }

    /** Told when the volume changes, to keep the system's volume panel in step. */
    @Volatile
    internal var onVolume: ((Int) -> Unit)? = null

    /**
     * Where the speaker is an output of the device ([SystemOutput]), its volume is Android's own: a step asked here is
     * asked of Android, which tells the speaker and tells [shown] in return.
     */
    @Volatile
    internal var system: ((Int) -> Unit)? = null

    /** The volume as Android has it, for the slider. */
    internal fun shown(step: Int) {
        _volume.value = step.coerceIn(0, STEPS)
    }

    internal fun set(status: Status) {
        _status.value = status
    }

    fun setVolume(step: Int) {
        val v = step.coerceIn(0, STEPS)
        if (v == _volume.value) return
        system?.let {
            it(v)
            return
        }
        _volume.value = v
        onVolume?.invoke(v)
        // A network round trip, off the caller's thread; a slide asks faster than the network
        // answers, so only the latest value is sent.
        if (pendingVolume.getAndSet(v) == null) volumeSender.execute(::sendVolume)
    }

    private val pendingVolume = java.util.concurrent.atomic.AtomicReference<Int?>(null)
    private val volumeSender = java.util.concurrent.Executors.newSingleThreadExecutor { Thread(it, "volume") }

    private fun sendVolume() {
        while (true) {
            val v = pendingVolume.getAndSet(null) ?: return
            try {
                sender?.setVolume(airplayDb(v))
            } catch (_: Exception) {
                // The session ended meanwhile: the next one starts at this volume anyway.
            }
        }
    }

    /** AirPlay's volume: −30 (quietest) … 0 dB, −144 for silence. */
    fun airplayDb(step: Int): Float = if (step <= 0) -144f else (step - STEPS).toFloat()
}

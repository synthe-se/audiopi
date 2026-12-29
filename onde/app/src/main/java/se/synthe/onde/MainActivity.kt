package se.synthe.onde

import android.Manifest
import android.app.Activity
import android.media.projection.MediaProjectionConfig
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.content.pm.PackageManager
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue

class MainActivity : ComponentActivity() {
    private lateinit var discovery: Discovery
    private var pending: Receiver? = null

    private val permissions = registerForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) {
        if (it[Manifest.permission.RECORD_AUDIO] == true) {
            askCapture()
        } else {
            pending = null
            Toast.makeText(this, R.string.denied_audio, Toast.LENGTH_LONG).show()
        }
    }

    private val capture = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        val receiver = pending ?: return@registerForActivityResult
        pending = null
        val data = result.data
        if (result.resultCode == Activity.RESULT_OK && data != null) {
            CaptureService.start(this, receiver, result.resultCode, data)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        Streaming.load(this)
        if (SystemOutput.available(this)) {
            // Nothing is captured here: the note about sharing the screen has nothing to say.
            Streaming.setOnboarded(this)
            SystemOutput.resume(this)
        } else if (Streaming.status.value !is Status.Playing) {
            // A crash or a kill while streaming left the phone muted: give its volume back.
            LocalOutput.restore(this)
        }
        discovery = Discovery(this)
        setContent {
            OndeTheme {
                val receivers by discovery.receivers.collectAsState()
                OndeScreen(receivers = receivers, onPlay = ::play, onStop = ::stop)
            }
        }
    }

    /** Android 17: one grant for the local network, instead of a device picker each time. */
    private val localNetwork = registerForActivityResult(ActivityResultContracts.RequestPermission()) {
        discovery.start()
    }

    override fun onStart() {
        super.onStart()
        if (Build.VERSION.SDK_INT >= 37 && checkSelfPermission(LOCAL_NETWORK) != PackageManager.PERMISSION_GRANTED) {
            localNetwork.launch(LOCAL_NETWORK)
        } else {
            discovery.start()
        }
    }

    override fun onStop() {
        discovery.stop()
        super.onStop()
    }

    private fun stop() {
        if (SystemOutput.available(this)) SystemOutput.stop(this) else CaptureService.stop(this)
    }

    private fun play(receiver: Receiver) {
        // The speaker is an output of this device: Android sends it the sound, nothing to capture nor to consent to.
        if (SystemOutput.available(this)) {
            SystemOutput.play(this, receiver)
            return
        }
        // Already capturing: move the stream, no new consent, nothing interrupted.
        if (Streaming.status.value.let { it is Status.Playing || it is Status.Connecting }) {
            CaptureService.switchTo(this, receiver)
            return
        }
        pending = receiver
        val wanted = buildList {
            add(Manifest.permission.RECORD_AUDIO)
            if (Build.VERSION.SDK_INT >= 33) add(Manifest.permission.POST_NOTIFICATIONS)
        }
        permissions.launch(wanted.toTypedArray())
    }

    /** The system's capture consent. Whole display: the single-app choice means nothing here. */
    private fun askCapture() {
        val mpm = getSystemService(MediaProjectionManager::class.java)
        val intent = if (Build.VERSION.SDK_INT >= 34) {
            mpm.createScreenCaptureIntent(MediaProjectionConfig.createConfigForDefaultDisplay())
        } else {
            mpm.createScreenCaptureIntent()
        }
        capture.launch(intent)
    }

    private companion object {
        const val LOCAL_NETWORK = "android.permission.ACCESS_LOCAL_NETWORK"
    }
}

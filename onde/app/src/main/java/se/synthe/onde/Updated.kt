package se.synthe.onde

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent

/**
 * An update kills Onde mid-stream, before it gives the device its sound back: the new
 * version does it as soon as it is installed.
 */
class Updated : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (intent.action == Intent.ACTION_MY_PACKAGE_REPLACED) LocalOutput.restore(context)
    }
}

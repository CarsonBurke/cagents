package dev.cagents.mobile.android.push

import android.content.Context
import android.content.pm.PackageManager
import android.util.Log
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.unifiedpush.android.connector.UnifiedPush
import org.unifiedpush.android.connector.data.ResolvedDistributor

/** The app that receives the computers' wakes for this one, asked for an endpoint for each computer. */
interface PushDistributor {
    /**
     * Asks for an endpoint for [instance], signed with [vapid]; it arrives
     * through [WakePushService]. False when nothing on the phone can serve one.
     */
    suspend fun subscribe(instance: String, vapid: String): Boolean

    /** Gives up the endpoint for [instance]. */
    suspend fun unsubscribe(instance: String)
}

/** The phone's UnifiedPush distributor, or the one built into the app. */
class UnifiedPushDistributor(private val context: Context) : PushDistributor {
    override suspend fun subscribe(instance: String, vapid: String): Boolean = withContext(Dispatchers.Main) {
        val distributor = distributor() ?: return@withContext false
        try {
            UnifiedPush.saveDistributor(context, distributor)
            UnifiedPush.register(context, instance = instance, vapid = vapid)
            true
        } catch (e: UnifiedPush.VapidNotValidException) {
            Log.w(TAG, "The computer's push key isn't valid", e)
            false
        }
    }

    override suspend fun unsubscribe(instance: String) {
        withContext(Dispatchers.Main) { UnifiedPush.unregister(context, instance) }
    }

    /**
     * The distributor to use, as `tryUseCurrentOrDefaultDistributor` picks
     * it, the one in use or the person's default, but without a picker,
     * since this may run in the background, and preferring the embedded
     * one: it is used whenever Google Play services can serve it, and
     * passed over for another distributor when they can't.
     */
    private fun distributor(): String? {
        val embedded = context.packageName
        val usable = { name: String -> name != embedded || playServices() }
        val installed = UnifiedPush.getDistributors(context)
        UnifiedPush.getAckDistributor(context)?.takeIf { it in installed && usable(it) }?.let { return it }
        (UnifiedPush.resolveDefaultDistributor(context) as? ResolvedDistributor.Found)?.packageName
            ?.takeIf(usable)?.let { return it }
        return if (playServices()) embedded else installed.firstOrNull { it != embedded }
    }

    private fun playServices(): Boolean = try {
        context.packageManager.getPackageInfo(PLAY_SERVICES, 0)
        true
    } catch (_: PackageManager.NameNotFoundException) {
        false
    }

    private companion object {
        const val TAG = "cagents-push"
        const val PLAY_SERVICES = "com.google.android.gms"
    }
}

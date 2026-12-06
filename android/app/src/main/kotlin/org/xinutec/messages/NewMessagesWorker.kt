package org.xinutec.messages

import android.Manifest
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.util.Log
import android.webkit.CookieManager
import androidx.core.app.NotificationCompat
import androidx.core.content.ContextCompat
import androidx.core.content.edit
import androidx.work.Constraints
import androidx.work.CoroutineWorker
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.NetworkType
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.net.HttpURLConnection
import java.net.URL
import java.net.URLEncoder
import java.util.concurrent.TimeUnit

/**
 * Asks messages.xinutec.org hourly what arrived since the last ask that the
 * settings page wants to hear about, and shows one notification per
 * conversation. Signed in with the WebView's own session cookie.
 */
class NewMessagesWorker(
    context: Context,
    params: WorkerParameters,
) : CoroutineWorker(context, params) {
    override suspend fun doWork(): Result {
        val prefs = applicationContext.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        val last = prefs.getString(KEY_CURSOR, null)
        val cookie =
            withContext(
                Dispatchers.Main,
            ) { CookieManager.getInstance().getCookie(NewMessages.APP_URL) }

        val url = NEW_URL + (last?.let { "?since=" + URLEncoder.encode(it, "UTF-8") } ?: "")
        val conn =
            (URL(url).openConnection() as HttpURLConnection).apply {
                cookie?.let { setRequestProperty("Cookie", it) }
                connectTimeout = TIMEOUT_MS
                readTimeout = TIMEOUT_MS
                instanceFollowRedirects = false
            }
        val body =
            try {
                when (val code = conn.responseCode) {
                    HttpURLConnection.HTTP_OK -> {
                        conn.inputStream.bufferedReader().use { it.readText() }
                    }

                    HttpURLConnection.HTTP_UNAUTHORIZED -> {
                        if (!prefs.getBoolean(KEY_TOLD_SIGN_IN, false) && signInAgain()) {
                            prefs.edit { putBoolean(KEY_TOLD_SIGN_IN, true) }
                        }
                        return Result.success()
                    }

                    // A cursor the server did not give: start again from now.
                    HttpURLConnection.HTTP_BAD_REQUEST -> {
                        Log.w(TAG, "the server refused the cursor; starting from now")
                        prefs.edit { remove(KEY_CURSOR) }
                        return Result.success()
                    }

                    else -> {
                        Log.w(TAG, "HTTP $code")
                        return Result.retry()
                    }
                }
            } catch (e: java.io.IOException) {
                // Off the VPN, usually: the next run asks again.
                Log.w(TAG, "could not reach the server: ${e.message}")
                return Result.retry()
            } finally {
                conn.disconnect()
            }

        val poll = NewMessages.parse(body)
        val shown = poll.byConversation()
        val delivered = shown.isNotEmpty() && show(shown)
        val next = poll.nextCursor(delivered, last)
        prefs.edit {
            putString(KEY_CURSOR, next)
            putBoolean(KEY_TOLD_SIGN_IN, false)
        }
        Log.i(TAG, "${poll.messages.size} new, ${shown.size} conversation(s), shown=$delivered")
        return Result.success()
    }

    private fun manager(): NotificationManager =
        applicationContext.getSystemService(NotificationManager::class.java)

    /** Whether the phone may show a notification at all. */
    private fun allowed(): Boolean =
        Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU ||
            ContextCompat.checkSelfPermission(
                applicationContext,
                Manifest.permission.POST_NOTIFICATIONS,
            ) ==
            PackageManager.PERMISSION_GRANTED

    private fun open(path: String?): PendingIntent =
        PendingIntent.getActivity(
            applicationContext,
            path.hashCode(),
            Intent(applicationContext, MainActivity::class.java).apply {
                flags = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP
                path?.let { putExtra(MainActivity.EXTRA_OPEN_PATH, it) }
            },
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )

    /** @return whether they reached the shade. */
    private fun show(shown: List<Shown>): Boolean {
        if (!allowed()) {
            Log.w(TAG, "POST_NOTIFICATIONS not granted; keeping the cursor")
            return false
        }
        manager().createNotificationChannel(
            NotificationChannel(CHANNEL_ID, "New messages", NotificationManager.IMPORTANCE_DEFAULT),
        )
        val onShow = manager().activeNotifications.associateBy { it.id }
        for (fresh in shown) {
            // Still in the shade, so not seen: its lines stay above the new ones.
            val s =
                onShow[fresh.key.hashCode()]?.notification?.let { n ->
                    val lines =
                        n.extras
                            .getCharSequenceArray(android.app.Notification.EXTRA_TEXT_LINES)
                            ?.map(CharSequence::toString)
                            .orEmpty()
                    fresh.after(lines, n.number.coerceAtLeast(lines.size))
                } ?: fresh
            val style = NotificationCompat.InboxStyle()
            s.lines.takeLast(MAX_LINES).forEach { style.addLine(it) }
            val notification =
                NotificationCompat
                    .Builder(applicationContext, CHANNEL_ID)
                    // Ours: a framework icon resolves against this package, finds
                    // nothing, and the notification is dropped without a word.
                    .setSmallIcon(R.drawable.ic_message)
                    .setContentTitle(s.title)
                    .setContentText(s.lines.last())
                    .setStyle(style)
                    .setNumber(s.count)
                    .setCategory(NotificationCompat.CATEGORY_MESSAGE)
                    .setGroup(GROUP)
                    .setAutoCancel(true)
                    .setContentIntent(open(s.path))
                    .build()
            manager().notify(s.key.hashCode(), notification)
        }
        return true
    }

    /** The session is gone: say so once, or the checks would stop without a word. */
    private fun signInAgain(): Boolean {
        if (!allowed()) return false
        manager().createNotificationChannel(
            NotificationChannel(CHANNEL_ID, "New messages", NotificationManager.IMPORTANCE_DEFAULT),
        )
        val notification =
            NotificationCompat
                .Builder(applicationContext, CHANNEL_ID)
                .setSmallIcon(R.drawable.ic_message)
                .setContentTitle("Sign in to messages")
                .setContentText("New-message notifications are paused until you sign in again.")
                .setAutoCancel(true)
                .setContentIntent(open(null))
                .build()
        manager().notify(SIGN_IN_ID, notification)
        return true
    }

    companion object {
        private const val TAG = "NewMessagesWorker"
        private const val PREFS = "new-messages"
        private const val KEY_CURSOR = "cursor"
        private const val KEY_TOLD_SIGN_IN = "told_sign_in"
        private const val CHANNEL_ID = "new-messages"
        private const val GROUP = "new-messages"
        private const val SIGN_IN_ID = 1
        private const val MAX_LINES = 6
        private const val TIMEOUT_MS = 20_000
        private const val NEW_URL = NewMessages.APP_URL + "api/notifications"
        private const val WORK_NAME = "new-messages"

        /** Hourly, with a network; KEEP, so opening the app does not restart the hour. */
        fun schedule(context: Context) {
            val work =
                PeriodicWorkRequestBuilder<NewMessagesWorker>(1, TimeUnit.HOURS)
                    .setConstraints(
                        Constraints.Builder().setRequiredNetworkType(NetworkType.CONNECTED).build(),
                    ).build()
            WorkManager
                .getInstance(context)
                .enqueueUniquePeriodicWork(WORK_NAME, ExistingPeriodicWorkPolicy.KEEP, work)
        }
    }
}

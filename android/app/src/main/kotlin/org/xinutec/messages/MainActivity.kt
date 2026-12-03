package org.xinutec.messages

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.ContextCompat
import org.xinutec.shell.ShellConfig
import org.xinutec.shell.WebShellActivity

/**
 * The messages archive viewer at [MESSAGES_URL], in the fleet's [WebShellActivity].
 * The WebView keeps the session cookie, so sign-in is once.
 *
 * Schedules the hourly check for new messages ([NewMessagesWorker]) and opens the
 * conversation a tapped notification names. Back from a conversation the app was
 * opened on goes to the list through the shell and the scaffold's route table, as
 * in every app, with nothing here.
 */
class MainActivity : WebShellActivity() {
    override val shell =
        ShellConfig(
            url = MESSAGES_URL,
            // The app and the Nextcloud login hop; anything else opens in the
            // browser.
            allowedHosts = setOf("messages.xinutec.org", NC_HOST),
        )

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        askToNotify()
        NewMessagesWorker.schedule(this)
    }

    /** A tapped notification's conversation, and only ever one of this app's. */
    override fun startUrl(intent: Intent?): String? =
        NewMessages.openable(intent?.getStringExtra(EXTRA_OPEN_PATH))

    /** Android 13+ shows nothing without it; asked on launch, and a refusal stands. */
    private fun askToNotify() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return
        if (ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) ==
            PackageManager.PERMISSION_GRANTED
        ) {
            return
        }
        notifyPermission.launch(Manifest.permission.POST_NOTIFICATIONS)
    }

    private val notifyPermission =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) { }

    companion object {
        // The messages archive viewer (HTTPS, VPN-only, behind a login).
        private const val MESSAGES_URL = "https://messages.xinutec.org/"

        // The Nextcloud identity provider the login bounces through.
        private const val NC_HOST = "dash.xinutec.org"

        /** The conversation a tapped notification opens, relative to the app's URL. */
        const val EXTRA_OPEN_PATH = "open_path"
    }
}

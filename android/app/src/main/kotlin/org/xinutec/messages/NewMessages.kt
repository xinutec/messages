package org.xinutec.messages

import org.json.JSONObject
import java.net.URLEncoder

/** One new message, as `GET /api/notifications` sends it (src/notify.rs). */
data class NewMessage(
    val origin: String,
    val conversationId: String,
    val conversation: String?,
    val network: String?,
    val sender: String?,
    val text: String?,
)

/** What the phone shows for one conversation. */
data class Shown(
    /** Stable per conversation, so a later poll replaces its notification. */
    val key: String,
    val title: String,
    val lines: List<String>,
    /** The conversation's page, relative to the app's URL. */
    val path: String,
    /** Messages it stands for, which can be more than the lines it keeps. */
    val count: Int = lines.size,
) {
    /**
     * This poll's lines after those of the conversation's notification still on
     * show, which this one replaces: what was not yet seen stays.
     */
    fun after(shownLines: List<String>, count: Int): Shown =
        copy(lines = shownLines + lines, count = count + this.count)
}

/** A poll's answer: what arrived, and the cursor to ask with next. */
data class NewMessages(
    val cursor: String,
    val messages: List<NewMessage>,
) {
    /** One notification per conversation, in the order each first arrived. */
    fun byConversation(): List<Shown> =
        messages.groupBy { it.origin to it.conversationId }.map { (key, group) ->
            val first = group.first()
            val name = first.conversation ?: first.sender ?: "A conversation"
            Shown(
                key = "${key.first}/${key.second}",
                title = first.network?.let { "$name · $it" } ?: name,
                lines = group.map { line(it, name) },
                path = "conversation/${key.first}/${URLEncoder.encode(key.second, "UTF-8")}",
            )
        }

    /**
     * The cursor to keep: this one once what it passes was shown, else the last.
     * Remembering a poll whose notifications never reached the shade would say
     * "told you" about messages nobody saw.
     */
    fun nextCursor(delivered: Boolean, last: String?): String? =
        if (messages.isEmpty() || delivered) cursor else last

    companion object {
        const val APP_URL = "https://messages.xinutec.org/"

        /** What a tapped notification may open: a conversation of this app's. */
        private val CONVERSATION = Regex("conversation/[a-z]+/[A-Za-z0-9%._~-]+")

        fun parse(json: String): NewMessages {
            val root = JSONObject(json)
            val list = root.getJSONArray("notifications")
            return NewMessages(
                cursor = root.getString("cursor"),
                messages = (0 until list.length()).map { message(list.getJSONObject(it)) },
            )
        }

        /** The URL to open for a notification's `path`, if it names a conversation. */
        fun openable(path: String?): String? =
            path?.takeIf { CONVERSATION.matches(it) }?.let { APP_URL + it }

        private fun message(o: JSONObject) =
            NewMessage(
                origin = o.getString("origin"),
                conversationId = o.getString("conversation_id"),
                conversation = o.text("conversation"),
                network = o.text("network"),
                sender = o.text("sender"),
                text = o.text("text"),
            )

        // Android's org.json reads an explicit null as the string "null".
        private fun JSONObject.text(key: String): String? =
            if (isNull(key)) null else getString(key)

        private fun line(m: NewMessage, name: String): String {
            val sender = m.sender ?: "Someone"
            return when {
                m.text == null -> "$sender sent a message"
                m.sender == null || m.sender == name -> m.text
                else -> "$sender: ${m.text}"
            }
        }
    }
}

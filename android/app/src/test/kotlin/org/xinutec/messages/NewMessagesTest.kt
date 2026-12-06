package org.xinutec.messages

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class NewMessagesTest {
    private val answer =
        """
        {"cursor":"9.2.3.4","notifications":[
          {"origin":"irc","conversation_id":"12","conversation":"alice","network":"examplenet",
           "kind":"direct","sender":"alice","text":"are you around?","ts":1000},
          {"origin":"irc","conversation_id":"40","conversation":"#lounge","network":"examplenet",
           "kind":"mention","sender":"bob","text":"mynick: look","ts":2000},
          {"origin":"irc","conversation_id":"12","conversation":"alice","network":"examplenet",
           "kind":"direct","sender":"alice","text":"hello?","ts":3000},
          {"origin":"signal","conversation_id":"group:a/b+c=","conversation":null,"network":null,
           "kind":"mention","sender":"Ann","text":null,"ts":4000}
        ]}
        """.trimIndent()

    @Test
    fun `each conversation is one notification, its lines in order`() {
        val shown = NewMessages.parse(answer).byConversation()
        assertEquals(
            listOf("alice · examplenet", "#lounge · examplenet", "Ann"),
            shown.map { it.title },
        )
        assertEquals(listOf("are you around?", "hello?"), shown[0].lines)
        assertEquals(listOf("bob: mynick: look"), shown[1].lines)
        assertEquals(listOf("Ann sent a message"), shown[2].lines)
    }

    @Test
    fun `a notification still on show keeps its lines, and the new ones follow`() {
        val alice = NewMessages.parse(answer).byConversation()[0]
        val merged = alice.after(listOf("earlier", "still unread"), count = 9)
        assertEquals(listOf("earlier", "still unread", "are you around?", "hello?"), merged.lines)
        assertEquals(11, merged.count)
        assertEquals(2, alice.count)
    }

    @Test
    fun `a notification opens its conversation, the id encoded`() {
        val shown = NewMessages.parse(answer).byConversation()
        assertEquals("conversation/irc/12", shown[0].path)
        assertEquals("conversation/signal/group%3Aa%2Fb%2Bc%3D", shown[2].path)
    }

    @Test
    fun `the cursor moves only once what it passes was shown`() {
        val poll = NewMessages.parse(answer)
        assertEquals("9.2.3.4", poll.nextCursor(delivered = true, last = "1.1.1.1"))
        assertEquals("1.1.1.1", poll.nextCursor(delivered = false, last = "1.1.1.1"))
        val quiet = NewMessages.parse("""{"cursor":"9.2.3.4","notifications":[]}""")
        assertEquals("9.2.3.4", quiet.nextCursor(delivered = false, last = null))
    }

    @Test
    fun `only a path into a conversation is opened`() {
        assertEquals(
            "https://messages.xinutec.org/conversation/irc/12",
            NewMessages.openable("conversation/irc/12"),
        )
        assertNull(NewMessages.openable("//evil.example/conversation/irc/12"))
        assertNull(NewMessages.openable("conversation/irc/../../x"))
        assertNull(NewMessages.openable("settings"))
        assertNull(NewMessages.openable(null))
    }
}

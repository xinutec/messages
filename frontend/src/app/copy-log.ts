// Turning selected messages into a chat log for the clipboard. Pure: the DOM
// says which messages are selected (thread.ts); the text comes from the model.
//
// The format is irssi's, the inverse of the `irclog` crate's parser, so a copied log
// reads like one that went in:
//
//     --- Day changed Thu Aug 13 2026
//     14:32 <user> hello there
//     14:35  * user waves
//
// An action's two spaces are irssi's; the parser matches on them.

import { attachmentLabel } from './attachment';
import { UNSHOWN } from './message-view';
import { Attachment, Message } from './models';

const pad2 = (n: number): string => String(n).padStart(2, '0');

/** irssi's `%H:%M`, in local time, as the screen shows. */
const hhmm = (d: Date): string => `${pad2(d.getHours())}:${pad2(d.getMinutes())}`;

/** irssi's `%a %b %d %Y` in the C locale, which is what `toDateString`
 *  produces in every locale; the `date` pipe would follow the app's. */
const dayMarker = (d: Date): string => `--- Day changed ${d.toDateString()}`;

/** An attachment as one bracketed line, named by `attachment.ts` as on screen.
 *  A voice message carries what the transcriber heard, as the screen shows it
 *  under the player, marked as transcribed rather than said. */
function attachmentLine(a: Attachment): string {
  const label = attachmentLabel(a);
  if (!a.available) return `[${label} (not stored)]`;
  return a.transcript != null ? `[${label}, transcribed: "${a.transcript}"]` : `[${label}]`;
}

/** One message's text, as the lines it occupies. A deleted message is one
 *  `(deleted)` line, covering its attachments too. */
function bodyLines(m: Message): string[] {
  if (m.deleted) return ['(deleted)'];
  const lines: string[] = [];
  if (m.body) lines.push(...m.body.split('\n'));
  for (const a of m.attachments) lines.push(attachmentLine(a));
  // As the screen says it, rather than a message the copy drops.
  if (lines.length === 0) return [`(${UNSHOWN})`];
  // On the last line, as a note about the whole message.
  if (m.edited) lines[lines.length - 1] += ' (edited)';
  return lines;
}

/** What the copied messages are a fragment of, for a copy that tried to take
 *  everything; see `thread.ts`. */
export interface LogScope {
  /** Messages in the whole conversation. */
  total: number;
}

/** A line saying the paste is only part of the conversation, which must travel
 *  with the text. A `--- ` marker, irssi's shape for a line nobody said. */
const omissionNotice = (copied: number, total: number): string =>
  `--- copied ${copied} of ${total} messages; the rest were not loaded on screen`;

/**
 * Selected messages as an irssi-style log. A day marker precedes the first
 * message and every day change. Each line repeats time and nick, including a
 * multi-line message's continuations, so any line stands alone. Reactions are
 * left out.
 */
export function formatChatLog(messages: readonly Message[], scope?: LogScope): string {
  const lines: string[] = [];
  let day: string | null = null;
  for (const m of messages) {
    const at = new Date(m.ts);
    const marker = dayMarker(at);
    if (marker !== day) {
      lines.push(marker);
      day = marker;
    }
    // An action's sender is inside the text; an event is irssi's `-!-`, what happened.
    const prefix =
      m.kind === 'action'
        ? `${hhmm(at)}  * ${m.sender} `
        : m.kind === 'event'
          ? `${hhmm(at)} -!- ${m.sender} `
          : `${hhmm(at)} <${m.sender}> `;
    for (const line of bodyLines(m)) lines.push(prefix + line);
  }
  // `<`: a stale total smaller than what we hold says nothing.
  if (scope != null && messages.length < scope.total) {
    lines.push(omissionNotice(messages.length, scope.total));
  }
  return lines.join('\n');
}

/**
 * The same log as `text/html`: a `<pre>`, which rich-text targets keep
 * monospaced, with every `<nick>` escaped.
 */
export function chatLogHtml(text: string): string {
  const escaped = text
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;');
  return `<pre>${escaped}</pre>`;
}

/** What a copy of these messages puts on the clipboard: one message's words as
 *  they are, two or more as the log, in both flavours. */
export function clipboardOf(messages: readonly Message[], scope?: LogScope): { text: string; html?: string } {
  if (messages.length === 1) return { text: bodyLines(messages[0]).join('\n') };
  const text = formatChatLog(messages, scope);
  return { text, html: chatLogHtml(text) };
}

/** Put text, and its rich flavour where the browser takes one, on the clipboard. */
export async function writeClipboard(text: string, html?: string): Promise<void> {
  if (html != null && typeof ClipboardItem !== 'undefined') {
    const item = new ClipboardItem({
      'text/plain': new Blob([text], { type: 'text/plain' }),
      'text/html': new Blob([html], { type: 'text/html' }),
    });
    await navigator.clipboard.write([item]);
  } else {
    await navigator.clipboard.writeText(text);
  }
}

import { HttpErrorResponse } from '@angular/common/http';
import { Injectable, inject } from '@angular/core';
import { firstValueFrom } from 'rxjs';

import { MessagesApi } from './messages-api';
import { Conversation, MessagesPage } from './models';

/** How many conversations are asked for at once. */
const AT_ONCE = 3;

/** Whether the kept newest page already has the newest message the list knows
 *  of. A conversation with no messages has nothing to keep. */
export function keptIsCurrent(kept: MessagesPage | null, c: Conversation): boolean {
  if (c.last_ts == null) return true;
  if (kept == null || kept.messages.length === 0) return false;
  return Math.max(...kept.messages.map((m) => m.ts)) >= c.last_ts;
}

/** Brings each conversation's newest page into the service worker's cache, so
 *  any of them opens at once and offline. It asks as a thread does, so the
 *  worker keeps the answer under the key the thread reads (ngsw-config's `api`
 *  group). A conversation whose kept page is current is not asked for again. */
@Injectable({ providedIn: 'root' })
export class Prefetch {
  private api = inject(MessagesApi);
  private running = false;

  /** Newest first, a few at a time; ends early when the network is gone. */
  async run(conversations: Conversation[]): Promise<void> {
    if (this.running) return;
    this.running = true;
    try {
      const queue = conversations
        .filter((c) => c.last_ts != null)
        .sort((a, b) => (b.last_ts ?? 0) - (a.last_ts ?? 0));
      let offline = false;
      const next = async (): Promise<void> => {
        for (let c = queue.shift(); c != null && !offline; c = queue.shift()) {
          if (keptIsCurrent(await this.api.keptMessages(c.origin, c.id), c)) continue;
          try {
            await firstValueFrom(this.api.messages(c.origin, c.id));
          } catch (e) {
            // No network: the rest would fail the same way. A refusal for one
            // conversation says nothing about the others.
            if (e instanceof HttpErrorResponse && (e.status === 0 || e.status === 504)) offline = true;
          }
        }
      };
      await Promise.all(Array.from({ length: AT_ONCE }, next));
    } finally {
      this.running = false;
    }
  }
}

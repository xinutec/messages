import { provideZonelessChangeDetection } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { HttpErrorResponse } from '@angular/common/http';
import { of, throwError } from 'rxjs';
import { describe, expect, it, vi } from 'vitest';

import { MessagesApi } from './messages-api';
import { Conversation, MessagesPage, Origin } from './models';
import { Prefetch, keptIsCurrent } from './prefetch';
import { fakeApi } from './test-api';
import { testMessage } from './test-message';

function conversation(id: string, last_ts: number | null): Conversation {
  return { origin: 'irc', id, name: id, kind: 'group', network: null, message_count: 1, last_ts, last: null, unread: 0, avatar: null };
}

function page(...ts: number[]): MessagesPage {
  return {
    messages: ts.map((t, i) => testMessage({ id: String(i), ts: t })),
    has_more: false,
    next_cursor: null,
    prev_cursor: null,
  };
}

describe('keptIsCurrent', () => {
  it('holds when the kept page has the newest message the list knows', () => {
    expect(keptIsCurrent(page(100, 200), conversation('a', 200))).toBe(true);
  });
  it('does not when the list knows a newer message, or nothing is kept', () => {
    expect(keptIsCurrent(page(100, 200), conversation('a', 300))).toBe(false);
    expect(keptIsCurrent(null, conversation('a', 300))).toBe(false);
    expect(keptIsCurrent(page(), conversation('a', 300))).toBe(false);
  });
  it('holds for a conversation with no messages', () => {
    expect(keptIsCurrent(null, conversation('a', null))).toBe(true);
  });
});

function setup(kept: Record<string, MessagesPage>, failing = new Set<string>()) {
  const api = fakeApi({
    keptMessages: vi.fn<MessagesApi['keptMessages']>((_o: Origin, id: string) => Promise.resolve(kept[id] ?? null)),
    messages: vi.fn<MessagesApi['messages']>((_o: Origin, id: string) =>
      failing.has(id) ? throwError(() => new HttpErrorResponse({ status: 0 })) : of(page(1)),
    ),
  });
  TestBed.configureTestingModule({
    providers: [provideZonelessChangeDetection(), { provide: MessagesApi, useValue: api }],
  });
  return { prefetch: TestBed.inject(Prefetch), api };
}

const asked = (api: ReturnType<typeof fakeApi>): string[] => api.messages.mock.calls.map((c) => c[1]);

describe('Prefetch', () => {
  it('asks only for what is not kept up to date, newest first', async () => {
    const { prefetch, api } = setup({ current: page(500), behind: page(100) });
    await prefetch.run([
      conversation('old', 50),
      conversation('current', 500),
      conversation('behind', 400),
      conversation('empty', null),
      conversation('never', 300),
    ]);
    expect(asked(api)).toEqual(['behind', 'never', 'old']);
    // The newest page, as a thread asks for it, so the worker keeps it under the same key.
    expect(api.messages.mock.calls.every((c) => c.length === 2)).toBe(true);
  });

  it('stops when the network is gone', async () => {
    const { prefetch, api } = setup({}, new Set(['a', 'b', 'c', 'd', 'e', 'f']));
    const cs = ['a', 'b', 'c', 'd', 'e', 'f'].map((id, i) => conversation(id, 100 - i));
    await prefetch.run(cs);
    expect(asked(api).length).toBeLessThan(cs.length);
  });

  it('runs once at a time', async () => {
    const { prefetch, api } = setup({});
    const cs = [conversation('a', 1)];
    await Promise.all([prefetch.run(cs), prefetch.run(cs)]);
    expect(asked(api)).toEqual(['a']);
  });
});

import { provideHttpClient, withInterceptors } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { provideZonelessChangeDetection } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { Link, linkInterceptor } from '@xinutec/ui-scaffold';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { MessagesApi } from './messages-api';

/** A poll on the app's clock, as the thread's is, against a server that gives
 *  `status` for `silentFor` and then answers. */
function run(status: number, silentFor: number, answeredFor: number) {
  TestBed.configureTestingModule({
    providers: [
      provideHttpClient(withInterceptors([linkInterceptor])),
      provideHttpClientTesting(),
      provideZonelessChangeDetection(),
    ],
  });
  const api = TestBed.inject(MessagesApi);
  const mock = TestBed.inject(HttpTestingController);
  TestBed.inject(Link).repeat(5000, () =>
    api.messages('signal', 'dm:alice').subscribe({ error: () => undefined }),
  );
  const asked: number[] = [];
  for (let t = 0; t < silentFor + answeredFor; t += 100) {
    for (const req of mock.match(() => true)) {
      asked.push(t);
      if (t < silentFor) req.flush(null, { status, statusText: 'silent' });
      else req.flush({ messages: [] });
    }
    vi.advanceTimersByTime(100);
  }
  return asked;
}

describe('the thread poll, under a silent server', () => {
  beforeEach(() => vi.useFakeTimers({ now: 1_000_000 }));
  afterEach(() => vi.useRealTimers());

  for (const status of [0, 504]) {
    it(`backs off on ${status} and resumes on the answer`, () => {
      const asked = run(status, 120_000, 10_000);
      const silent = asked.filter((t) => t < 120_000).length;
      const after = asked.filter((t) => t >= 120_000);
      // A five-second beat would be 24; the backoff waits up to 15 s. A 504 is
      // the service worker answering for a missing network, not the server.
      expect(silent).toBeLessThan(15);
      expect(after.length).toBeGreaterThan(1);
    });
  }
});

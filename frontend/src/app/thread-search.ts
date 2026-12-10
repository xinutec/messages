// Search within the open conversation: the box, what it found, and whether the
// search ran at all. A failed search says so, rather than "no matches". On a
// phone the shell's own box is hidden while a thread is open, so this is the
// one there.

import { type DestroyRef, type Signal, signal } from '@angular/core';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { Subject, catchError, of, switchMap } from 'rxjs';

import { MessagesApi } from './messages-api';
import { Origin, SearchHit } from './models';

export class ThreadSearch {
  readonly open = signal(false);
  readonly query = signal('');
  readonly hits = signal<SearchHit[] | null>(null);
  readonly busy = signal(false);
  readonly failed = signal(false);
  private readonly asked = new Subject<string>();

  /** Lives as long as the thread whose `DestroyRef` it is handed. */
  constructor(
    api: MessagesApi,
    where: Signal<{ origin: Origin; id: string } | null>,
    destroyRef: DestroyRef,
  ) {
    // `switchMap`, so a slow answer cannot land after a newer one.
    this.asked
      .pipe(
        switchMap((q) => {
          const w = where();
          // Offered only on a routed conversation; never widened to global.
          if (!w) return of<SearchHit[]>([]);
          return api.search(q, w).pipe(
            catchError(() => {
              this.failed.set(true);
              return of<SearchHit[]>([]);
            }),
          );
        }),
        takeUntilDestroyed(destroyRef),
      )
      .subscribe((hits) => {
        this.hits.set(hits);
        this.busy.set(false);
      });
  }

  toggle(): void {
    const open = !this.open();
    this.open.set(open);
    if (!open) {
      this.query.set('');
      this.hits.set(null);
      this.failed.set(false);
    }
  }

  run(): void {
    const q = this.query().trim();
    if (!q) {
      this.hits.set(null);
      return;
    }
    this.busy.set(true);
    this.failed.set(false);
    this.asked.next(q);
  }
}

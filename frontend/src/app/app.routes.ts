import { Routes } from '@angular/router';

import { Settings } from './settings';
import { Thread } from './thread';

/**
 * Routes, both rendering `Thread` in the shell's outlet:
 *
 *   /                            → the shell with an empty thread pane
 *   /conversation/:origin/:id    → that conversation's thread
 *   /settings                    → which messages the phone notifies about
 *
 * The origin filter, the place the reader was (`?from`) and a landing (`?at`, a
 * message; `?on`, a day) are query params; see reader-place.ts.
 * `withComponentInputBinding()` binds `:origin` and `:id` to the Thread's inputs.
 * Up from a conversation is the list, keeping the origin filter and dropping the
 * paged-back depth; the bar draws it (`@xinutec/ui-scaffold`).
 */
export const routes: Routes = [
  {
    path: 'conversation/:origin/:id',
    component: Thread,
    data: { up: { path: '/', keep: ['origin'], label: 'Back to conversations' } },
  },
  // A page of its own: the shell gives it the right-hand pane (see `PANE_PAGES` in app.ts).
  {
    path: 'settings',
    component: Settings,
    data: { up: { path: '/', label: 'Back to conversations' } },
  },
  { path: '', component: Thread },
  { path: '**', redirectTo: '' },
];

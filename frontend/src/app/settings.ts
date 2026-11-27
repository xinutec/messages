import { Component, computed, inject, signal } from '@angular/core';
import { MatSlideToggleModule } from '@angular/material/slide-toggle';
import { scaffoldTitle } from '@xinutec/ui-scaffold';

import { ORIGIN_LABELS } from './list-row';
import { MessagesApi } from './messages-api';
import { NotifyKind, NotifyRule, Origin } from './models';

/** IRC first: it is the source the phone has no other app for. */
const ORDER: Origin[] = ['irc', 'signal', 'telegram', 'gchat'];

const KIND_LABELS: Record<NotifyKind, string> = {
  direct: 'Direct messages',
  mention: 'Mentions of me',
};

export type RulesState = { state: 'loading' } | { state: 'failed' } | { state: 'loaded'; rules: NotifyRule[] };

/** One source's switches, as the page lists them. */
export interface RuleGroup {
  origin: Origin;
  label: string;
  rules: NotifyRule[];
}

/** Which new messages the phone notifies about: a switch per source and kind,
 *  kept on the server, which the phone's hourly check reads. */
@Component({
  selector: 'app-settings',
  imports: [MatSlideToggleModule],
  templateUrl: './settings.html',
  styleUrl: './settings.scss',
})
export class Settings {
  private api = inject(MessagesApi);

  readonly kindLabels = KIND_LABELS;
  readonly list = signal<RulesState>({ state: 'loading' });
  readonly error = signal<string | null>(null);

  readonly groups = computed<RuleGroup[]>(() => {
    const list = this.list();
    if (list.state !== 'loaded') return [];
    return ORDER.map((origin) => ({
      origin,
      label: ORIGIN_LABELS[origin],
      rules: list.rules.filter((r) => r.origin === origin),
    })).filter((g) => g.rules.length > 0);
  });

  constructor() {
    scaffoldTitle(() => 'Notifications');
    this.api.notifyRules().subscribe({
      next: (rules) => this.list.set({ state: 'loaded', rules }),
      // dev-lint: allow-error-as-data `failed` is the failure, a state of its own that the page says aloud
      error: () => this.list.set({ state: 'failed' }),
    });
  }

  /** Flip a switch at once, and put it back if the server does not keep it. */
  toggle(rule: NotifyRule, enabled: boolean): void {
    const before = this.list();
    if (before.state !== 'loaded') return;
    const changed = { origin: rule.origin, kind: rule.kind, enabled };
    const same = (r: NotifyRule): boolean => r.origin === rule.origin && r.kind === rule.kind;
    this.list.set({ state: 'loaded', rules: before.rules.map((r) => (same(r) ? changed : r)) });
    this.error.set(null);
    this.api.setNotifyRules([changed]).subscribe({
      next: (rules) => this.list.set({ state: 'loaded', rules }),
      error: () => {
        this.list.set(before);
        this.error.set("Couldn't save that switch; it is back as it was.");
      },
    });
  }
}

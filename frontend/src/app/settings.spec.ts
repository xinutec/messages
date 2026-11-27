import { provideZonelessChangeDetection } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import { Subject, of, throwError } from 'rxjs';
import { describe, expect, it, vi } from 'vitest';

import { MessagesApi } from './messages-api';
import { NotifyRule } from './models';
import { Settings } from './settings';
import { type FakeApi, fakeApi } from './test-api';

const RULES: NotifyRule[] = [
  { origin: 'irc', kind: 'direct', enabled: true },
  { origin: 'irc', kind: 'mention', enabled: true },
  { origin: 'signal', kind: 'direct', enabled: false },
  { origin: 'signal', kind: 'mention', enabled: false },
  { origin: 'telegram', kind: 'direct', enabled: false },
  { origin: 'gchat', kind: 'direct', enabled: false },
];

function setup(over: Partial<FakeApi> = {}): { settings: Settings; api: FakeApi; text: () => string } {
  const api = fakeApi(over);
  TestBed.configureTestingModule({
    providers: [provideZonelessChangeDetection(), provideRouter([]), { provide: MessagesApi, useValue: api }],
  });
  const fixture = TestBed.createComponent(Settings);
  fixture.detectChanges();
  const text = (): string => {
    fixture.detectChanges();
    return (fixture.nativeElement as HTMLElement).textContent ?? '';
  };
  return { settings: fixture.componentInstance, api, text };
}

describe('Settings', () => {
  it('shows each source with the switches it has', () => {
    const { settings, text } = setup({ notifyRules: vi.fn<MessagesApi['notifyRules']>(() => of(RULES)) });
    expect(settings.groups().map((g) => [g.label, g.rules.map((r) => r.kind)])).toEqual([
      ['IRC', ['direct', 'mention']],
      ['Signal', ['direct', 'mention']],
      ['Telegram', ['direct']],
      ['Google Chat', ['direct']],
    ]);
    expect(text()).toContain('Mentions of me');
  });

  it('says it is loading, and says so when it could not load', () => {
    const answer = new Subject<NotifyRule[]>();
    const { text } = setup({ notifyRules: vi.fn<MessagesApi['notifyRules']>(() => answer) });
    expect(text()).toContain('Loading');
    answer.error(new Error('offline'));
    expect(text()).toContain("Couldn't load");
  });

  it('saves a switch and shows what the server kept', () => {
    const kept = RULES.map((r) => (r.origin === 'signal' && r.kind === 'direct' ? { ...r, enabled: true } : r));
    const { settings, api } = setup({
      notifyRules: vi.fn<MessagesApi['notifyRules']>(() => of(RULES)),
      setNotifyRules: vi.fn<MessagesApi['setNotifyRules']>(() => of(kept)),
    });
    settings.toggle({ origin: 'signal', kind: 'direct', enabled: false }, true);
    expect(api.setNotifyRules).toHaveBeenCalledWith([{ origin: 'signal', kind: 'direct', enabled: true }]);
    expect(settings.groups()[1].rules[0].enabled).toBe(true);
    expect(settings.error()).toBeNull();
  });

  it('puts a switch back, and says so, when saving fails', () => {
    const { settings } = setup({
      notifyRules: vi.fn<MessagesApi['notifyRules']>(() => of(RULES)),
      setNotifyRules: vi.fn<MessagesApi['setNotifyRules']>(() => throwError(() => new Error('offline'))),
    });
    settings.toggle({ origin: 'irc', kind: 'mention', enabled: true }, false);
    expect(settings.groups()[0].rules[1].enabled).toBe(true);
    expect(settings.error()).toContain("Couldn't save");
  });
});

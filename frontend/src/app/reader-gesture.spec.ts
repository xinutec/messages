import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { ReaderGesture } from './reader-gesture';

/** An event as the list hears it, from `target`. */
function from(target: Element, e: Event): Event {
  target.dispatchEvent(e);
  return e;
}

describe('ReaderGesture', () => {
  let list: HTMLElement;
  let bubble: HTMLElement;
  let gesture: ReaderGesture;

  beforeEach(() => {
    vi.useFakeTimers();
    list = document.createElement('div');
    bubble = document.createElement('div');
    list.append(bubble);
    document.body.append(list);
    gesture = new ReaderGesture(() => list);
  });
  afterEach(() => {
    list.remove();
    vi.useRealTimers();
  });

  it('starts with the wheel, a dragging finger or a page key, and ends when it goes quiet', () => {
    for (const e of [new Event('wheel'), new Event('touchmove'), new KeyboardEvent('keydown', { key: 'PageUp' })]) {
      gesture.input(from(bubble, e));
      expect(gesture.scrolling()).toBe(true);
      vi.advanceTimersByTime(200);
      expect(gesture.scrolling()).toBe(false);
    }
  });

  it('is not started by a tap on a message, another key, or a key in a field', () => {
    gesture.input(from(bubble, new Event('pointerdown')));
    gesture.input(from(bubble, new KeyboardEvent('keydown', { key: 'a' })));
    const box = document.createElement('textarea');
    list.append(box);
    gesture.input(from(box, new KeyboardEvent('keydown', { key: 'ArrowUp' })));
    expect(gesture.scrolling()).toBe(false);
  });

  it('lasts through a momentum scroll', () => {
    gesture.input(from(bubble, new Event('wheel')));
    for (let i = 0; i < 5; i++) {
      vi.advanceTimersByTime(150);
      gesture.prolong();
    }
    expect(gesture.scrolling()).toBe(true);
  });

  it('lasts as long as the scrollbar is held', () => {
    gesture.input(from(list, new Event('pointerdown')));
    vi.advanceTimersByTime(5000);
    expect(gesture.scrolling()).toBe(true);
    gesture.letGo();
    vi.advanceTimersByTime(200);
    expect(gesture.scrolling()).toBe(false);
  });
});

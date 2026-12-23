// Whose scroll a scroll is. The thread moves the view itself (a landing, a page
// loading above, a resize), and a scroll event does not say who caused it.

/** How long without a scroll ends the reader's gesture: past a momentum
 *  scroll's frames, short of the thread's own next move. */
const IDLE_MS = 200;

/** Keys that scroll the list when focus is not in a field. */
const SCROLL_KEYS = new Set(['PageUp', 'PageDown', 'Home', 'End', 'ArrowUp', 'ArrowDown', ' ']);

/**
 * A scroll is the reader's only while a scrolling gesture of theirs is under way
 * (`input`): the wheel, a finger dragging, the scrollbar held, a page key. It
 * lasts until the scrolling stops, so a momentum scroll counts. The thread's own
 * scrolls, a picture loading and a tap or a key in the box are not the reader's,
 * and decide nothing about where they are.
 */
export class ReaderGesture {
  private underWay = false;
  /** The scrollbar is held; the gesture lasts until it is let go. */
  private holdingScrollbar = false;
  private idle: ReturnType<typeof setTimeout> | null = null;

  constructor(
    /** The scroll container; a getter, since it exists only once rendered. */
    private readonly list: () => HTMLElement | undefined,
  ) {}

  scrolling(): boolean {
    return this.underWay;
  }

  /** Input that starts the reader's scrolling, and nothing else: a tap on a
   *  message or a key in the box touches the thread without moving it. */
  input(e: Event): void {
    const scrolls =
      e.type === 'wheel' ||
      e.type === 'touchmove' ||
      // On the list itself, not a bubble in it: its scrollbar.
      (e.type === 'pointerdown' && e.target === this.list()) ||
      (e instanceof KeyboardEvent && SCROLL_KEYS.has(e.key) && !typingIn(e.target));
    if (!scrolls) return;
    if (e.type === 'pointerdown') this.holdingScrollbar = true;
    this.underWay = true;
    this.prolong();
  }

  letGo(): void {
    if (!this.holdingScrollbar) return;
    this.holdingScrollbar = false;
    this.prolong();
  }

  /** The view is still moving: the gesture ends `IDLE_MS` after the last of it. */
  prolong(): void {
    this.stop();
    this.idle = setTimeout(() => {
      this.idle = null;
      if (!this.holdingScrollbar) this.underWay = false;
    }, IDLE_MS);
  }

  /** Drop the timer: on leaving, or to start it again. */
  stop(): void {
    if (this.idle != null) clearTimeout(this.idle);
    this.idle = null;
  }
}

/** Focus is in something that takes keys itself: the box, the search field. */
function typingIn(target: EventTarget | null): boolean {
  return (
    target instanceof HTMLElement &&
    (target.isContentEditable || ['INPUT', 'TEXTAREA', 'SELECT'].includes(target.tagName))
  );
}

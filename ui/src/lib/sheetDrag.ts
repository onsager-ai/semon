type SheetState = {
  modals: HTMLDialogElement[];
  serial: number;
  locks: number;
  scroll: [number, number];
};

// Shared and host bundles can each contain this module. Keep one state per
// document across those copies, without retaining discarded documents.
const stateKey = Symbol.for('semon.ui.sheetState.v1');
const states = ((
  globalThis as typeof globalThis & {
    [stateKey]?: WeakMap<Document, SheetState>;
  }
)[stateKey] ??= new WeakMap<Document, SheetState>());

export function createSheetHandle() {
  const handle = document.createElement('div');
  handle.setAttribute('data-ui-sheet-handle', '');
  handle.setAttribute('aria-hidden', 'true');
  handle.append(document.createElement('span'));
  return handle;
}

/** Modal-local input/geometry only; dismissal and history remain with the host. */
export function holdModalSheet(
  dialog: HTMLDialogElement,
  body: HTMLElement,
  close: () => void,
  draggable = true,
) {
  const state: SheetState = states.get(document) ?? {
    modals: [],
    serial: 0,
    locks: 0,
    scroll: [0, 0],
  };
  states.set(document, state);
  const { modals } = state;
  const mobile = draggable && window.matchMedia('(max-width: 760px)').matches;
  const geometry = mobile ? new CSSStyleSheet() : null,
    name = 'semon-sheet-' + ++state.serial;
  if (geometry) {
    document.adoptedStyleSheets = [...document.adoptedStyleSheets, geometry];
    dialog.classList.add(name);
    if (state.locks++ === 0) {
      state.scroll = [window.scrollX, window.scrollY];
      document.documentElement.classList.add('ui-sheet-open');
    }
  }
  modals.push(dialog);
  let gesture: {
    source: string;
    id: number;
    start: number;
    y: number;
    at: number;
    body: boolean;
    eligible: boolean;
    target: Element | null;
  } | null = null;
  let distance = 0,
    suppressUntil = 0,
    touchAt = -Infinity,
    disposed = false;
  let suppressTarget: Element | null = null;
  function translate(y: number) {
    distance = Number.isFinite(y) ? Math.max(0, Math.min(y, 1e5)) : 0;
    geometry?.replaceSync('.' + name + '{transform:translateY(' + distance + 'px)}');
  }
  function current() {
    if (!dialog.isConnected || !dialog.open) {
      close();
      release();
      return false;
    }
    return modals.at(-1) === dialog;
  }
  function boundary(event: Event, delta: number, inside: boolean) {
    const room = body.scrollHeight - body.clientHeight;
    if (
      !inside ||
      room <= 1 ||
      (delta < 0 && body.scrollTop <= 0) ||
      (delta > 0 && body.scrollTop >= room - 1)
    )
      event.preventDefault();
  }
  function input(event: Event) {
    if (!current()) return;
    const target = event.target instanceof Element ? event.target : null;
    if (event.type === 'wheel') {
      boundary(event, (event as WheelEvent).deltaY, !!target && body.contains(target));
      return;
    }
    const touch = event.type.startsWith('touch'),
      pointer = event.type.startsWith('pointer'),
      source = touch ? 'touch' : pointer ? 'pointer' : 'mouse',
      point = touch
        ? ((event as TouchEvent).touches[0] ?? (event as TouchEvent).changedTouches[0])
        : (event as MouseEvent),
      id = pointer
        ? (event as PointerEvent).pointerId
        : touch
          ? ((point as Touch | undefined)?.identifier ?? 0)
          : 0,
      start = /down$|start$/.test(event.type),
      end = /up$|end$|cancel$/.test(event.type),
      now = performance.now();
    if (touch) touchAt = now;
    if (touch && (event as TouchEvent).touches.length > 1) {
      gesture = null;
      translate(0);
      return;
    }
    if (!point) return;
    if (start) {
      if (!touch && (event as MouseEvent).button !== 0) return;
      if (source === 'mouse' && (gesture || now - touchAt < 500)) return;
      if (pointer && gesture?.source === 'touch') return;
      const handle = target?.closest('[data-ui-sheet-handle]');
      const inside = !!target && body.contains(target);
      gesture = {
        source,
        id,
        start: point.clientY,
        y: point.clientY,
        at: now,
        body: inside,
        target,
        eligible:
          mobile &&
          !!target &&
          target !== dialog &&
          dialog.contains(target) &&
          (!!handle ||
            (body.scrollTop <= 0 &&
              !target.closest('button, input, textarea, select, a, [contenteditable]'))),
      };
      dialog.removeAttribute('data-ui-sheet-settling');
      return;
    }
    if (!gesture || gesture.source !== source || gesture.id !== id) return;
    if (end) {
      // A short sheet can leave less than 140px between its handle and the
      // viewport edge. Keep deliberate drags reachable without requiring a flick.
      const dismiss =
        !event.type.endsWith('cancel') &&
        (distance > Math.max(60, dialog.getBoundingClientRect().height * 0.48) ||
          (distance > 60 && distance / Math.max(1, now - gesture.at) > 0.8));
      if (distance > 3 && !event.type.endsWith('cancel')) {
        suppressUntil = now + 500;
        suppressTarget = gesture.target;
      }
      gesture = null;
      if (!window.matchMedia('(prefers-reduced-motion: reduce)').matches)
        dialog.setAttribute('data-ui-sheet-settling', '');
      translate(0);
      if (dismiss) close();
      return;
    }
    const delta = gesture.y - point.clientY;
    gesture.y = point.clientY;
    if (gesture.eligible && (!gesture.body || distance > 0 || body.scrollTop <= 0)) {
      const dy = point.clientY - gesture.start;
      if (dy > 0 || distance > 0) {
        event.preventDefault();
        translate(dy);
        return;
      }
    }
    boundary(event, delta, gesture.body);
  }
  function click(event: Event) {
    if (
      performance.now() < suppressUntil &&
      event.target instanceof Element &&
      suppressTarget?.contains(event.target)
    ) {
      event.preventDefault();
      event.stopImmediatePropagation();
      suppressUntil = 0;
    }
  }
  const types = [
    'wheel',
    'touchstart',
    'touchmove',
    'touchend',
    'touchcancel',
    'pointerdown',
    'pointermove',
    'pointerup',
    'pointercancel',
    'mousedown',
    'mousemove',
    'mouseup',
  ];
  for (const type of types)
    document.addEventListener(type, input, { capture: true, passive: false });
  dialog.addEventListener('click', click, true);
  function release() {
    if (disposed) return;
    disposed = true;
    for (const type of types) document.removeEventListener(type, input, true);
    dialog.removeEventListener('click', click, true);
    modals.splice(modals.indexOf(dialog), 1);
    gesture = null;
    if (geometry) {
      document.adoptedStyleSheets = document.adoptedStyleSheets.filter((item) => item !== geometry);
      dialog.classList.remove(name);
      dialog.removeAttribute('data-ui-sheet-settling');
      if (--state.locks === 0) {
        document.documentElement.classList.remove('ui-sheet-open');
        window.scrollTo(...state.scroll);
      }
    }
  }
  return release;
}

import { test } from 'node:test';
import assert from 'node:assert/strict';
import { build } from 'esbuild';
import { createHash } from 'node:crypto';
import { readFile } from 'node:fs/promises';

const { outputFiles } = await build({
  entryPoints: [new URL('../src/lib/sheetDrag.ts', import.meta.url).pathname],
  bundle: true,
  write: false,
  format: 'esm',
  platform: 'node',
});
const moduleURL =
  'data:text/javascript;base64,' + Buffer.from(outputFiles[0].text).toString('base64');
const { holdModalSheet } = await import(moduleURL);

function fixture(
  t,
  { reduced = false, mobile = true, holdSheet = holdModalSheet, height = 400, eventMs = 20 } = {},
) {
  class Element extends EventTarget {
    constructor(kind = '') {
      super();
      this.kind = kind;
      this.parent = null;
      this.attributes = new Map();
      const classes = new Set();
      this.classList = {
        add: (name) => classes.add(name),
        remove: (name) => classes.delete(name),
        contains: (name) => classes.has(name),
      };
      this.scrollTop = 0;
      this.scrollHeight = 700;
      this.clientHeight = 200;
      this.isConnected = true;
      this.open = true;
    }
    get parentElement() {
      return this.parent;
    }
    setAttribute(name, value) {
      this.attributes.set(name, value);
    }
    removeAttribute(name) {
      this.attributes.delete(name);
    }
    contains(node) {
      return node === this || (!!node?.parent && this.contains(node.parent));
    }
    closest(selector) {
      if (selector === '[data-ui-sheet-handle]') return this.kind === 'handle' ? this : null;
      return this.kind === 'handle' ? this : null;
    }
    getBoundingClientRect() {
      return { height };
    }
  }
  class Sheet {
    text = '';
    replaceSync(value) {
      this.text = value;
    }
  }
  const document = new EventTarget();
  document.documentElement = new Element();
  document.adoptedStyleSheets = [];
  let now = 1000,
    closed = 0;
  const phone = new EventTarget();
  phone.matches = mobile;
  const mediaListeners = new Set();
  const addMedia = phone.addEventListener.bind(phone);
  const removeMedia = phone.removeEventListener.bind(phone);
  phone.addEventListener = (type, listener) => {
    mediaListeners.add(listener);
    addMedia(type, listener);
  };
  phone.removeEventListener = (type, listener) => {
    mediaListeners.delete(listener);
    removeMedia(type, listener);
  };
  const window = {
    scrollX: 7,
    scrollY: 140,
    matchMedia: (query) => (query.includes('max-width') ? phone : { matches: reduced }),
    scrollTo(x, y) {
      this.scrollX = x;
      this.scrollY = y;
    },
  };
  const globals = {
    document,
    window,
    Element,
    CSSStyleSheet: Sheet,
    getComputedStyle: (node) => ({ overflowY: node.overflowY ?? 'visible' }),
    performance: { now: () => now },
  };
  const originals = new Map();
  for (const [key, value] of Object.entries(globals)) {
    originals.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
    Object.defineProperty(globalThis, key, { configurable: true, value });
  }
  const dialog = new Element(),
    body = new Element(),
    handle = new Element('handle'),
    header = new Element();
  body.parent = handle.parent = header.parent = dialog;
  const release = holdSheet(dialog, body, () => {
    closed++;
    release();
  });
  t.after(() => {
    release();
    for (const [key, descriptor] of originals) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else delete globalThis[key];
    }
  });
  function emit(type, target, y = 100, extra = {}) {
    now += eventMs;
    const event = new Event(type, { bubbles: true, cancelable: true });
    const point = { identifier: 1, clientY: y, clientX: extra.clientX ?? 100 };
    Object.defineProperties(event, {
      target: { value: target },
      clientY: { value: y },
      clientX: { value: 100 },
      button: { value: 0 },
      pointerId: { value: 1 },
      pointerType: { value: 'touch' },
      touches: { value: /end$|cancel$/.test(type) ? [] : [point] },
      changedTouches: { value: [point] },
      ...Object.fromEntries(Object.entries(extra).map(([key, value]) => [key, { value }])),
    });
    if (type === 'click') dialog.dispatchEvent(event);
    else document.dispatchEvent(event);
    return event.defaultPrevented;
  }
  const translation = () =>
    Number(document.adoptedStyleSheets.at(-1)?.text.match(/translateY\((\d+)px\)/)?.[1] ?? 0);
  return {
    document,
    window,
    phone,
    mediaListeners,
    dialog,
    body,
    handle,
    header,
    emit,
    translation,
    release,
    closed: () => closed,
  };
}

for (const [start, move, end] of [
  ['touchstart', 'touchmove', 'touchend'],
  ['pointerdown', 'pointermove', 'pointerup'],
  ['mousedown', 'mousemove', 'mouseup'],
]) {
  test(start + ': live short drag snaps back; long drag closes once', (t) => {
    const f = fixture(t);
    f.emit(start, f.handle);
    assert.equal(f.emit(move, f.handle, 128), true);
    assert.equal(f.translation(), 28);
    f.emit(end, f.handle, 128);
    assert.equal(f.translation(), 0);
    assert.equal(f.closed(), 0);
    assert.equal(f.dialog.attributes.has('data-ui-sheet-settling'), true);
    f.emit(start, f.handle);
    f.emit(move, f.handle, 310);
    assert.equal(f.translation(), 210);
    f.emit(end, f.handle, 310);
    assert.equal(f.closed(), 1);
    assert.equal(f.document.adoptedStyleSheets.length, 0);
  });

  test(start + ': slow drags dismiss short sheets within the viewport', (t) => {
    // Model a short Analytics slice with 124px below its handle center. These
    // 200ms gestures cannot satisfy the 0.8px/ms flick condition.
    const f = fixture(t, { height: 148, eventMs: 100 });
    for (const distance of [28, 69]) {
      f.emit(start, f.handle);
      f.emit(move, f.handle, 100 + distance);
      assert.equal(f.translation(), distance);
      f.emit(end, f.handle, 100 + distance);
      assert.equal(f.translation(), 0);
      assert.equal(f.closed(), 0);
    }
    f.emit(start, f.handle);
    f.emit(move, f.handle, 224);
    assert.equal(f.translation(), 124);
    f.emit(end, f.handle, 224);
    assert.equal(f.closed(), 1);
    assert.equal(f.document.adoptedStyleSheets.length, 0);
  });

  test(start + ': slow drags on tall sheets retain the proportional threshold', (t) => {
    const f = fixture(t, { eventMs: 200 });
    f.emit(start, f.handle);
    f.emit(move, f.handle, 291);
    f.emit(end, f.handle, 291);
    assert.equal(f.closed(), 0);
    assert.equal(f.translation(), 0);
    f.emit(start, f.handle);
    f.emit(move, f.handle, 293);
    f.emit(end, f.handle, 293);
    assert.equal(f.closed(), 1);
  });
}

test('body and header hand off at the top; a scrolled body keeps the gesture', (t) => {
  const f = fixture(t);
  for (const target of [f.body, f.header]) {
    f.emit('pointerdown', target);
    f.emit('pointermove', target, 124);
    assert.equal(f.translation(), 24);
    f.emit('pointerup', target, 124);
  }
  f.body.scrollTop = 120;
  f.emit('pointerdown', f.body);
  assert.equal(f.emit('pointermove', f.body, 180), false);
  assert.equal(f.translation(), 0);
  f.body.scrollTop = 0;
  f.emit('pointermove', f.body, 300);
  assert.equal(f.translation(), 0, 'reaching the top must not steal an existing scroll');
  f.emit('pointerup', f.body, 300);
  assert.equal(f.closed(), 0);
  f.body.scrollTop = 120;
  f.emit('pointerdown', f.handle);
  f.emit('pointermove', f.handle, 124);
  assert.equal(f.translation(), 24, 'the handle remains usable with scrolled content');
});

test('cancel, upward drags and reduced motion return immediately without dismissal', (t) => {
  const f = fixture(t, { reduced: true });
  f.emit('touchstart', f.handle);
  f.emit('touchmove', f.handle, 128);
  f.emit('touchend', f.handle, 128);
  assert.equal(f.translation(), 0);
  assert.equal(f.dialog.attributes.has('data-ui-sheet-settling'), false);
  f.emit('touchstart', f.handle);
  f.emit('touchmove', f.handle, 320);
  f.emit('touchcancel', f.handle, 320);
  assert.equal(f.translation(), 0);
  assert.equal(f.closed(), 0);
  f.emit('touchstart', f.handle);
  f.emit('touchmove', f.handle, 60);
  assert.equal(f.translation(), 0);
});

test('paired pointer/touch events are handled once and synthetic mouse events are ignored', (t) => {
  const f = fixture(t);
  f.emit('pointerdown', f.handle);
  f.emit('touchstart', f.handle);
  f.emit('pointermove', f.handle, 128);
  f.emit('touchmove', f.handle, 128);
  assert.equal(f.translation(), 28);
  f.emit('pointerup', f.handle, 128);
  assert.equal(f.translation(), 28);
  f.emit('touchend', f.handle, 128);
  assert.equal(f.translation(), 0);
  f.emit('mousedown', f.handle);
  f.emit('mousemove', f.handle, 320);
  f.emit('mouseup', f.handle, 320);
  assert.equal(f.closed(), 0);
});

test('boundary and backdrop guards contain wheel and touch movement', (t) => {
  const f = fixture(t);
  assert.equal(f.emit('wheel', f.body, 100, { deltaY: -96 }), true);
  assert.equal(f.emit('wheel', f.body, 100, { deltaY: 96 }), false);
  f.body.scrollTop = 500;
  assert.equal(f.emit('wheel', f.body, 100, { deltaY: 96 }), true);
  f.emit('touchstart', f.body);
  assert.equal(f.emit('touchmove', f.body, 76), true);
  f.emit('touchend', f.body, 76);
  f.emit('touchstart', f.dialog);
  assert.equal(f.emit('touchmove', f.dialog, 124), true);
  assert.equal(f.emit('wheel', f.dialog, 100, { deltaY: 96 }), true);
});

test('nested teardown keeps the parent locked and restores the original page offset once', (t) => {
  const f = fixture(t);
  const child = new globalThis.Element(),
    childBody = new globalThis.Element();
  childBody.parent = child;
  const releaseChild = holdModalSheet(child, childBody, () => {});
  assert.equal(f.document.documentElement.classList.contains('ui-sheet-open'), true);
  releaseChild();
  releaseChild();
  assert.equal(f.document.documentElement.classList.contains('ui-sheet-open'), true);
  f.body.scrollTop = 100;
  assert.equal(f.emit('wheel', f.body, 100, { deltaY: 96 }), false);
  f.window.scrollX = f.window.scrollY = 0;
  f.release();
  assert.equal(f.document.documentElement.classList.contains('ui-sheet-open'), false);
  assert.deepEqual([f.window.scrollX, f.window.scrollY], [7, 140]);
});

test('distinct bundle copies share nested sheet gestures, locks and class names', async (t) => {
  const parentCopy = await import(moduleURL + '#copy=parent');
  const childCopy = await import(moduleURL + '#copy=child');
  assert.notEqual(parentCopy.holdModalSheet, childCopy.holdModalSheet);
  const f = fixture(t, { holdSheet: parentCopy.holdModalSheet });
  f.emit('pointerdown', f.handle);
  f.emit('pointermove', f.handle, 124);
  f.emit('pointerup', f.handle, 124);
  const parentGeometry = f.document.adoptedStyleSheets[0];
  const parentRule = parentGeometry.text;
  const child = new globalThis.Element(),
    childBody = new globalThis.Element(),
    childHandle = new globalThis.Element('handle');
  child.parent = f.body;
  childBody.parent = childHandle.parent = child;
  let childClosed = 0,
    restores = 0;
  const scrollTo = f.window.scrollTo.bind(f.window);
  f.window.scrollTo = (x, y) => {
    restores++;
    scrollTo(x, y);
  };
  const releaseChild = childCopy.holdModalSheet(child, childBody, () => {
    childClosed++;
    child.open = false;
    releaseChild();
  });
  t.after(releaseChild);
  assert.equal(f.document.adoptedStyleSheets.length, 2);
  // Only the topmost sheet may contain input, even when the target is in its parent.
  assert.equal(f.emit('wheel', f.body, 100, { deltaY: 96 }), true);
  f.emit('pointerdown', childHandle);
  f.emit('pointermove', childHandle, 310);
  assert.equal(f.translation(), 210);
  assert.equal(parentGeometry.text, parentRule);
  const childRule = f.document.adoptedStyleSheets[1].text;
  assert.notEqual(childRule.split('{')[0], parentRule.split('{')[0]);
  f.window.scrollX = f.window.scrollY = 0;
  f.emit('pointerup', childHandle, 310);
  assert.equal(childClosed, 1);
  assert.equal(f.closed(), 0);
  assert.equal(f.dialog.open, true);
  assert.equal(f.document.adoptedStyleSheets.length, 1);
  assert.equal(f.document.documentElement.classList.contains('ui-sheet-open'), true);
  assert.equal(restores, 0, 'closing the child must retain the parent scroll lock');
  assert.equal(f.emit('wheel', f.body, 100, { deltaY: 96 }), false);
  f.release();
  assert.equal(f.document.documentElement.classList.contains('ui-sheet-open'), false);
  assert.equal(f.document.adoptedStyleSheets.length, 0);
  assert.equal(restores, 1);
  assert.deepEqual([f.window.scrollX, f.window.scrollY], [7, 140]);
});

test('desktop modal content has no drag transform or mobile page lock', (t) => {
  const f = fixture(t, { mobile: false });
  f.emit('pointerdown', f.header);
  f.emit('pointermove', f.header, 320);
  f.emit('pointerup', f.header, 320);
  assert.equal(f.closed(), 0);
  assert.equal(f.document.adoptedStyleSheets.length, 0);
  assert.equal(f.document.documentElement.classList.contains('ui-sheet-open'), false);
});

test('vendored UI-28 checker retains the pinned bytes', async () => {
  const bytes = await readFile(new URL('../../tests/ui/lib/bottom-sheet.mjs', import.meta.url));
  assert.equal(
    createHash('sha256').update(bytes).digest('hex'),
    'd7d3d0ff773aed1fb4a63e1b48acba25f55ecf145d1709f82fd772528437d45c',
  );
});

test('snap-back from option text suppresses a synthesized parent click but keeps keyboard clicks', (t) => {
  const f = fixture(t);
  const option = new globalThis.Element('div role=option');
  const span = new globalThis.Element('span');
  option.parent = f.body;
  span.parent = option;
  f.emit('pointerdown', span);
  f.emit('pointermove', span, 128);
  f.emit('pointerup', option, 128);
  assert.equal(f.translation(), 0);
  assert.equal(f.closed(), 0);
  assert.equal(f.emit('click', option, 128, { detail: 0 }), false);
  assert.equal(f.emit('click', option, 128, { detail: 1 }), true);
  assert.equal(f.emit('click', option, 128, { detail: 1 }), false);
  f.emit('pointerdown', span);
  f.emit('pointermove', span, 128);
  f.emit('pointerup', option, 128);
  f.emit('pointerdown', option);
  assert.equal(f.emit('click', option, 100, { detail: 1 }), false);
});

test('live breakpoint changes acquire and release geometry and scroll locks', (t) => {
  const f = fixture(t, { mobile: false });
  assert.equal(f.mediaListeners.size, 1);
  f.phone.matches = true;
  f.phone.dispatchEvent(new Event('change'));
  assert.equal(f.document.adoptedStyleSheets.length, 1);
  assert.equal(f.document.documentElement.classList.contains('ui-sheet-open'), true);
  f.emit('pointerdown', f.handle);
  f.emit('pointermove', f.handle, 128);
  assert.equal(f.translation(), 28);
  f.phone.matches = false;
  f.phone.dispatchEvent(new Event('change'));
  assert.equal(f.document.adoptedStyleSheets.length, 0);
  assert.equal(f.document.documentElement.classList.contains('ui-sheet-open'), false);
  f.phone.matches = true;
  f.phone.dispatchEvent(new Event('change'));
  f.emit('pointerup', f.handle, 310);
  assert.equal(f.closed(), 0, 'a resize must discard the active gesture');
  assert.equal(f.translation(), 0);
  assert.equal(f.document.adoptedStyleSheets.length, 1);
  f.release();
  assert.equal(f.mediaListeners.size, 0);
  f.phone.dispatchEvent(new Event('change'));
  assert.equal(f.document.adoptedStyleSheets.length, 0);
});

test('inner scrollable descendants retain wheel and touch scrolling in both directions', (t) => {
  const f = fixture(t);
  const inner = new globalThis.Element();
  inner.parent = f.body;
  inner.overflowY = 'auto';
  inner.scrollTop = 80;
  f.body.scrollTop = 500;
  assert.equal(f.emit('wheel', inner, 100, { deltaY: 96 }), false);
  f.body.scrollTop = 0;
  assert.equal(f.emit('wheel', inner, 100, { deltaY: -96 }), false);
  f.emit('touchstart', inner);
  assert.equal(f.emit('touchmove', inner, 124), false);
  assert.equal(f.translation(), 0);
  f.emit('touchend', inner, 124);
  inner.scrollTop = 0;
  assert.equal(f.emit('wheel', inner, 100, { deltaY: -96 }), true);
  f.emit('touchstart', f.dialog);
  assert.equal(f.emit('touchmove', f.dialog, 124, { cancelable: false }), false);
});

test('body gestures need vertical intent and a deadzone; handles respond immediately', (t) => {
  const f = fixture(t);
  f.emit('pointerdown', f.body);
  assert.equal(f.emit('pointermove', f.body, 103), false);
  assert.equal(f.translation(), 0);
  assert.equal(f.emit('pointermove', f.body, 108, { clientX: 150 }), false);
  assert.equal(f.translation(), 0);
  f.emit('pointerup', f.body, 108);
  f.emit('pointerdown', f.body);
  f.emit('pointermove', f.body, 106, { clientX: 101 });
  assert.equal(f.translation(), 6);
  f.emit('pointerup', f.body, 106);
  f.emit('pointerdown', f.handle);
  f.emit('pointermove', f.handle, 101, { clientX: 150 });
  assert.equal(f.translation(), 1);
});

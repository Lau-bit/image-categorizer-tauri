// Numbers that roll to their new value, digit by digit, like a mechanical counter (the user's
// pick, ABC test 2026-12-29). Written in app-styles/src and copied into an app by
// `node sync.mjs` there: never edit a copy.
//
//   <script src="numbers.js" data-prefix="myapp"></script>
//   numbers.set(element, 12)                       instead of element.textContent = 12
//   numbers.set(element, n, { format, key, still })
//     format   the number as text; the words around it may be part of it ("12 repos")
//     key      for an element that is made anew on every redraw: what the number is
//     still    show it without motion (a count that is still climbing during a scan)
//   numbers.line(host, 'status', [[12, n => `${n} repos`], ' · ', [3, n => `${n} drafts`]])
//   numbers.on = false                             the app's own switch; remembered, on at first
//
// A number rolls from the value the user last SAW to the one there is now, so:
//   - the first value stands still, and so does a view that opens with nothing new in it
//   - what changed while the window was in the background, or in a view that was closed,
//     rolls when they come back to it
//   - null means "not known yet": shown, never rolled from
// The element holds the right text the whole time: the passing digits are generated content.
'use strict';

(() => {
  const { prefix = 'app' } = document.currentScript?.dataset ?? {};
  const SWITCH = `${prefix}:anim:numbers`;
  const isOn = () => localStorage.getItem(SWITCH) !== '0';
  localStorage.removeItem('abc:numbers'); // the letter tried in the ABC test; this line can go in 2027

  const EASING = 'cubic-bezier(0.16, 1, 0.3, 1)';
  const ROLL_MS = 440;
  // Each place to the left lands this much later.
  const STAGGER_MS = 60;
  // Closer together than this is a stream, not a change: it is only shown.
  const HURRY_MS = 200;
  // A redraw within this time starts the roll over in the new element.
  const REDRAW_MS = 400;

  const css = new CSSStyleSheet();
  css.replaceSync(`
    num-face { display: inline-block; white-space: pre; font-variant-numeric: tabular-nums; }
    num-digit { display: inline-block; }
    num-digit.rolls { clip-path: inset(0); }
    num-strip { display: inline-block; position: relative; }
    num-strip::before { position: absolute; left: 0; right: 0; text-align: center; white-space: pre; }
    num-strip[data-above]::before { content: attr(data-above); bottom: 100%; }
    num-strip[data-below]::before { content: attr(data-below); top: 100%; }
  `);
  document.adoptedStyleSheets.push(css);

  // Element names of their own, not span: an app's ".stat span" must not reach in here.
  const make = (name, text = '') => {
    const node = document.createElement(name);
    node.textContent = text;
    return node;
  };
  const isDigit = ch => ch >= '0' && ch <= '9';

  // Puts the new text in `el` in pieces and returns the digits that changed, each with the one
  // that stood in its place before. Places are counted from the right, as in a sum: 9 -> 10
  // changes the ones and adds a ten.
  function changedDigits(el, before, text) {
    const old = [...before].filter(isDigit);
    const digits = [];
    const pieces = [...text].reverse().map(ch => {
      if (!isDigit(ch)) return document.createTextNode(ch);
      const node = make('num-digit', ch);
      digits.push({ node, ch, was: old.pop() ?? ' ' });
      return node;
    });
    const face = make('num-face');
    face.append(...pieces.reverse());
    face.normalize();
    el.replaceChildren(face);
    return digits.filter(({ ch, was }) => ch !== was);
  }

  // The digits that pass on the way, the old one first.
  function passing(was, ch, up) {
    const passed = [was];
    if (was === ' ') return passed;
    const turn = up ? 1 : 9;
    for (let d = (Number(was) + turn) % 10; d !== Number(ch); d = (d + turn) % 10) passed.push(String(d));
    return passed;
  }

  const rolling = new WeakMap(); // element -> { text, face }
  const isRolling = (el, text) => {
    const run = rolling.get(el);
    return run?.text === text && run.face.parentNode === el; // not if the app has written over it
  };

  // Up when the number grew, down when it shrank.
  function roll(el, before, text, up) {
    const animations = changedDigits(el, before, text).map(({ node, ch, was }, i) => {
      const passed = passing(was, ch, up);
      const strip = make('num-strip', ch);
      node.classList.add('rolls');
      node.replaceChildren(strip);
      if (up) strip.dataset.above = passed.join('\n');
      else strip.dataset.below = passed.reverse().join('\n');
      return strip.animate(
        { transform: [`translateY(${passed.length * (up ? 100 : -100)}%)`, 'none'] },
        { duration: ROLL_MS + i * STAGGER_MS, easing: EASING },
      );
    });
    const run = { text, face: el.firstChild };
    rolling.set(el, run);
    Promise.allSettled(animations.map(animation => animation.finished)).then(() => {
      if (rolling.get(el) !== run || !isRolling(el, text)) return;
      rolling.delete(el);
      el.textContent = text;
    });
  }

  // ----------------------------------------------------- what the user has seen
  const memos = new Map(); // key, or the element itself -> { el, seen, value, format, at, run }
  const waiting = new Set();
  let asked = 0;
  const request = () => { asked ||= requestAnimationFrame(flush); };

  function flush() {
    asked = 0;
    if (!document.hasFocus()) return;
    const now = performance.now();
    for (const memo of waiting) {
      if (!memo.el.checkVisibility()) continue;
      waiting.delete(memo);
      const { el, seen: from, value: to, format, at = -Infinity } = memo;
      memo.seen = to;
      memo.at = now;
      const before = format(from);
      const text = format(to);
      if (now - at < HURRY_MS || before === text || !isOn()) continue;
      memo.run = { from, to, until: now + REDRAW_MS };
      roll(el, before, text, to > from);
    }
  }
  window.addEventListener('focus', request);
  // A view that was opened with a click has its numbers on screen in the next frame.
  document.addEventListener('click', () => { if (waiting.size) request(); });

  function set(el, value, { format = String, key = el, still = false } = {}) {
    let memo = memos.get(key);
    if (!memo) memos.set(key, memo = {});
    const redrawn = memo.el && memo.el !== el;
    Object.assign(memo, { el, value, format });
    const text = format(value);
    if (!isRolling(el, text)) {
      rolling.delete(el);
      if (el.textContent !== text || el.firstElementChild) el.textContent = text;
    }
    waiting.delete(memo);
    if (value == null) return;
    if (memo.seen == null || still) { memo.seen = value; return; }
    const { run } = memo;
    if (redrawn && run?.to === value && performance.now() < run.until) {
      memo.seen = run.from;
      memo.at = undefined;
    }
    if (memo.seen === value) return;
    waiting.add(memo);
    request();
  }

  // A line of text with numbers in it: strings, and [value, format] where a number stands.
  function line(host, name, parts) {
    const found = parts.map((part, i) => Array.isArray(part) ? { node: make('num-part'), part, key: `${name}:${i}` } : { node: part });
    host.replaceChildren(...found.map(({ node }) => node));
    for (const { node, part, key } of found) if (part) set(node, part[0], { format: part[1], key });
  }

  window.numbers = {
    set, line,
    get on() { return isOn(); },
    set on(value) { localStorage.setItem(SWITCH, value ? '1' : '0'); },
  };
})();

// Tooltips in the app's own look. Every `title` in the page gets one by itself: it is taken off the element
// while the pointer is on it, so that Windows' own never shows, and put back afterwards. How a title is written
// decides how it is laid out:
//   "Close (Esc)"            the keys at the end are drawn as keys
//   "One sentence. More."    the first sentence stands out from the rest
//   "Size: 2 MB\nType: ..."  lines of this form become a small table; so do lines with a tab in them
// One that would only repeat what can already be read in full does not show.
//
//   tips.rich(element, build, { beside, wait })   a tooltip built when it is about to show: `build` returns
//                                                 nodes, or a title to lay out as above
'use strict';

const tips = (() => {
  const WAIT_MS = 420;
  // The next one comes at once while going along a row of buttons.
  const NEXT_MS = 80;
  const WARM_MS = 400;
  // Long enough to get from the element into its tooltip.
  const LEAVE_MS = 160;
  const GAP = 8;
  const EDGE = 8;
  const SELECTOR = '[title], [data-tip], [data-tip-held]';

  const rich = new WeakMap();
  // `enter`: the pointer can go into it, to select and copy. `follow`: it comes up at the pointer.
  let look = { name: 'panel', enter: true, follow: false };
  let held = null;
  let pointer = { x: 0, y: 0 };
  // Where the pointer was when the page last moved under it: what then lies there was not pointed at.
  let restedAt = null;
  let closedAt = 0;
  let leaving = 0;

  const box = document.createElement('div');
  box.className = 'tip';
  box.id = 'tip';
  box.setAttribute('role', 'tooltip');
  box.hidden = true;
  document.body.append(box);

  const make = (tag, className, ...content) => {
    const node = document.createElement(tag);
    if (className) node.className = className;
    node.append(...content);
    return node;
  };

  // --- Laying out a title ------------------------------------------------------------------------

  const KEY = String.raw`(?:Alt|Ctrl|Shift|Esc|Enter|Mouse \d|[←↑→↓]|F\d+)`;
  const KEYS_AT_END = new RegExp(String.raw`^(.*?)\s*\((${KEY}(?:(?:\+| or )${KEY})*)\)$`, 's');

  function keys(text) {
    const parts = text.split(' or ').map(combination => make('span', 'tip-keys', ...combination.split('+').map(key => make('kbd', '', key))));
    return parts.flatMap((part, index) => (index ? [' or ', part] : [part]));
  }

  /** The text, with a key to hold drawn as one. */
  function words(text) {
    const at = text.match(/^(.*\bHold )([A-Z])\b(.*)$/s);
    return at ? [at[1], make('kbd', '', at[2]), at[3]] : [text];
  }

  function layOut(title) {
    const [, text, atEnd] = title.match(KEYS_AT_END) || [null, title, ''];
    const lines = text.split('\n').map(line => line.trim()).filter(Boolean);
    const content = [];
    let table = null;
    lines.forEach((line, index) => {
      const pair = line.match(/^(.+?)\t(.+)$/) || (lines.length > 1 && line.match(/^([A-Z][\w &-]{1,22}): (.+)$/));
      if (pair) {
        if (!table) content.push(table = make('dl', 'tip-table'));
        table.append(make('dt', line.includes('\t') ? 'is-typed' : '', pair[1]), make('dd', '', pair[2]));
        return;
      }
      table = null;
      const [, first, more] = (!index && line.match(/^(.+?[.!?])\s+(?=[A-Z“"])(.+)$/s)) || [null, line, ''];
      content.push(make('p', index ? 'tip-more' : 'tip-lead', ...words(first)));
      if (more) content.push(make('p', 'tip-more', ...words(more)));
    });
    if (atEnd) {
      const last = content.at(-1);
      if (last?.tagName === 'P') last.append(' ', ...keys(atEnd));
      else content.push(make('p', 'tip-lead', ...keys(atEnd)));
    }
    return content;
  }

  /** Whether the element already shows all of `title`. */
  function repeats(element, title) {
    const plain = text => text.replace(/[\s,.’']/g, '');
    const wanted = plain(title);
    let shown = [element, ...element.querySelectorAll('*')].reverse().find(node => plain(node.textContent) === wanted);
    if (!shown) return false;
    while (shown !== element && getComputedStyle(shown).display === 'inline') shown = shown.parentElement;
    return shown.scrollWidth <= shown.clientWidth + 1 && shown.scrollHeight <= shown.clientHeight + 2;
  }

  // --- Which element -----------------------------------------------------------------------------

  /** Takes the titles off `element` and everything around it: Windows shows the nearest one that is left. */
  function takeTitles(element) {
    const taken = new Map();
    for (let node = element; node; node = node.parentElement) {
      if (!node.hasAttribute('title')) continue;
      taken.set(node, node.getAttribute('title'));
      node.removeAttribute('title');
    }
    return taken;
  }

  function hold(target, wait) {
    held = { target, taken: takeTitles(target), wait, armed: 0, closed: false, shown: false };
    target.setAttribute('data-tip-held', '');
    titles.observe(target, { attributes: true, attributeFilter: ['title'] });
    if (!restedAt) arm();
  }

  function arm() {
    const warm = performance.now() - closedAt < WARM_MS;
    held.armed = setTimeout(show, warm ? NEXT_MS : held.wait);
  }

  function letGo() {
    clearTimeout(leaving);
    leaving = 0;
    if (!held) return;
    close();
    titles.disconnect();
    held.target.removeAttribute('data-tip-held');
    // One the app wrote in the meantime stands.
    for (const [node, title] of held.taken) if (!node.hasAttribute('title')) node.setAttribute('title', title);
    held = null;
  }

  // The app may write a new title while the pointer is there (Maximize becomes Restore down).
  const titles = new MutationObserver(() => {
    const { target } = held || {};
    if (!target?.hasAttribute('title')) return;
    held.taken.set(target, target.getAttribute('title'));
    target.removeAttribute('title');
    if (held.shown) show();
  });

  // --- Showing it --------------------------------------------------------------------------------

  let watch = 0;

  function show() {
    if (!held || held.closed) return;
    const { target } = held;
    if (!target.isConnected || document.body.classList.contains('pointer-dragging')) return;
    const own = rich.get(target);
    let content = own ? own.build(look) : held.taken.get(target);
    if (typeof content === 'string') content = content && !repeats(target, content) ? layOut(content) : null;
    if (!content?.length) return close();
    box.replaceChildren(make('div', 'tip-body', ...content));
    box.dataset.look = look.name;
    box.classList.toggle('is-rich', !!own);
    box.classList.toggle('can-enter', look.enter);
    box.hidden = false;
    place(target, own);
    if (!held.shown) {
      // With Windows' animations off it still fades, but stays put.
      const rise = matchMedia('(prefers-reduced-motion: reduce)').matches ? '0 0' : '0 3px';
      box.animate([{ opacity: 0, translate: rise }, { opacity: 1, translate: '0 0' }], { duration: 110, easing: 'ease-out' });
    }
    held.shown = true;
    if (!target.hasAttribute('aria-describedby')) {
      target.setAttribute('aria-describedby', 'tip');
      held.described = true;
    }
    // A list that is drawn anew takes the element away without a word.
    clearInterval(watch);
    watch = setInterval(() => { if (!held?.target.isConnected) letGo(); }, 250);
  }

  function place(target, own) {
    const limit = { right: document.documentElement.clientWidth - EDGE, bottom: innerHeight - EDGE };
    const [width, height] = [box.offsetWidth, box.offsetHeight];
    const clamp = (value, size, end) => Math.max(EDGE, Math.min(value, end - size));
    const at = target.getBoundingClientRect();
    let [x, y] = [0, 0];
    const beside = own?.beside?.getBoundingClientRect();
    if (look.follow && !held.byKeyboard) {
      x = clamp(pointer.x + 12, width, limit.right);
      y = pointer.y + 20 + height > limit.bottom ? pointer.y - height - 12 : pointer.y + 20;
    } else if (beside && (beside.right + GAP + width <= limit.right || beside.left - GAP - width >= EDGE)) {
      x = beside.right + GAP + width <= limit.right ? beside.right + GAP : beside.left - GAP - width;
      y = at.top - 8;
    } else {
      // On something wide, near the pointer rather than in the middle.
      const middle = at.width > 260 && !held.byKeyboard ? pointer.x : at.left + at.width / 2;
      x = clamp(middle - width / 2, width, limit.right);
      y = at.bottom + GAP + height <= limit.bottom ? at.bottom + GAP : at.top - GAP - height;
    }
    box.style.left = `${Math.round(x)}px`;
    box.style.top = `${Math.round(clamp(y, height, limit.bottom))}px`;
  }

  /** Hides it; the element stays held, so that it does not come back until the pointer has been elsewhere. */
  function close() {
    clearTimeout(held?.armed);
    clearInterval(watch);
    if (!held?.shown) return;
    held.shown = false;
    if (held.described) held.target.removeAttribute('aria-describedby');
    held.described = false;
    box.hidden = true;
    closedAt = performance.now();
  }

  function dismiss() {
    if (!held) return;
    close();
    held.closed = true;
  }

  // --- The pointer and the keyboard --------------------------------------------------------------

  const targetAt = node => (node instanceof Element ? node.closest(SELECTOR) : null);

  document.addEventListener('pointerover', event => {
    pointer = { x: event.clientX, y: event.clientY };
    if (box.contains(event.target)) {
      clearTimeout(leaving);
      leaving = 0;
      return;
    }
    let target = targetAt(event.target);
    if (held && target === held.target) {
      clearTimeout(leaving);
      leaving = 0;
      return;
    }
    if (held) {
      if (!target && held.shown && look.enter) {
        leaving ||= setTimeout(letGo, LEAVE_MS);
        return;
      }
      letGo();
      // Letting go put titles back, on the elements around it too.
      target = targetAt(event.target);
    }
    if (target && !event.buttons) hold(target, rich.get(target)?.wait ?? WAIT_MS);
  }, true);

  document.addEventListener('pointermove', event => {
    pointer = { x: event.clientX, y: event.clientY };
    if (!restedAt || Math.hypot(pointer.x - restedAt.x, pointer.y - restedAt.y) < 4) return;
    restedAt = null;
    if (held && !held.shown && !held.closed) arm();
  }, { capture: true, passive: true });

  document.documentElement.addEventListener('pointerleave', letGo);
  document.addEventListener('pointerdown', event => { if (!box.contains(event.target)) dismiss(); }, true);
  document.addEventListener('scroll', event => {
    if (box.contains(event.target)) return;
    restedAt = pointer;
    if (held && event.target.contains(held.target)) letGo();
  }, { capture: true, passive: true });
  // Scrolling on from inside a tooltip that has nothing to scroll means the page behind it.
  box.addEventListener('wheel', () => { if (box.scrollHeight <= box.clientHeight) letGo(); }, { passive: true });
  document.addEventListener('keydown', event => {
    // B uncovers what the blur covers, in here too; Ctrl+C copies what is selected in here.
    if (['Shift', 'Control', 'Alt', 'b', 'B'].includes(event.key) || event.ctrlKey) return;
    dismiss();
  }, true);
  window.addEventListener('blur', letGo);
  window.addEventListener('resize', letGo);

  document.addEventListener('focusin', event => {
    const target = targetAt(event.target);
    if (!target || target !== event.target || !target.matches(':focus-visible') || target.matches('input:not([type="checkbox"], [type="range"]), textarea')) return;
    if (held?.target === target) return;
    letGo();
    restedAt = null;
    hold(target, WAIT_MS);
    held.byKeyboard = true;
  });
  document.addEventListener('focusout', event => { if (held?.byKeyboard && held.target === event.target) letGo(); });

  return {
    /** `beside`: the element it goes next to, where it covers neither that nor what is being read. */
    rich(element, build, { beside = null, wait = WAIT_MS } = {}) {
      rich.set(element, { build, beside, wait });
      element.setAttribute('data-tip', '');
    },
    setLook(next) {
      letGo();
      look = next;
    },
    /** Shows the one of `element` without the pointer being there. */
    demo(element) {
      letGo();
      restedAt = null;
      const at = element.getBoundingClientRect();
      pointer = { x: at.left + 40, y: at.top + 12 };
      hold(element, 0);
    },
    hide: letGo,
  };
})();

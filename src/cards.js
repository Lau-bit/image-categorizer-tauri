// The cards of the image grid: the picture, what it is called and what it shows. The rest (the date, the
// pickers, the buttons) takes as little room as it can, and the measurements are in a tooltip.
//
// Every card in a list is equally tall, whatever it has to say: the grid's scrolling counts on it.
'use strict';

const cards = (() => {
  const api = window.categorizerAPI;
  // How long the pointer rests on a card's text before the whole of it comes up.
  const READ_MS = 600;
  // Enough for hours of scrolling; past it they are simply asked for again.
  const KEEP_TEXTS = 5000;

  const ICONS = {
    read: '<path d="M3 4h10M3 8h10M3 12h6"/>',
    open: '<path d="M9.500 2.800h3.700v3.700M13 3 7.500 8.500M11.800 9.500v2.700a1 1 0 0 1-1 1H3.800a1 1 0 0 1-1-1V5.200a1 1 0 0 1 1-1h2.700"/>',
    move: '<path d="M7 13H3.200a1 1 0 0 1-1-1V4.200a1 1 0 0 1 1-1h2.900l1.400 1.600h5.300a1 1 0 0 1 1 1v1.400M8.500 10.500h5.300M11.600 8.300l2.200 2.200-2.200 2.200"/>',
    show: '<path d="M2.200 12V4.200a1 1 0 0 1 1-1h2.900l1.400 1.600h5.300a1 1 0 0 1 1 1V12a1 1 0 0 1-1 1H3.200a1 1 0 0 1-1-1z"/>',
  };
  const QUICK = `
    <div class="card-quick">
      ${[
        ['read', 'Read all', 'Read everything the analyses wrote: the description, the text on screen and the labels'],
        ['open', 'Open', 'Open in the default viewer'],
        ['show', 'Show', 'Show the file in Explorer'],
        ['move', 'Move', 'Move the file to another folder of the library'],
      ].map(([key, name, title]) => `
        <button class="card-icon" type="button" data-do="${key}" aria-label="${name}" title="${title}">
          <svg viewBox="0 0 16 16" aria-hidden="true">${ICONS[key]}</svg>
        </button>`).join('')}
    </div>`;

  // How wide a card is, in tiles, and who builds it when it is not `build` below.
  let wide = 1;
  let builder = null;

  // --- What the image shows, in words -------------------------------------------------------------

  let texts = new Map();
  let textsOf = null;
  const shown = new WeakMap();

  // The library is read again after every analysis; a description written by it changes one of these.
  const stamp = image => `${image.visionDescChars ?? ''}|${image.rating ?? ''}`;

  function textOf(image) {
    const text = texts.get(image.hash);
    return textsOf === state.library?.root && text?.stamp === stamp(image) ? text : null;
  }

  // Openings that say only that it is a picture. The first few words are what a card has room for.
  const OPENINGS = [
    /^(?:(?:this|the) (?:image|picture|photo|photograph|screenshot)|this|it) (?:is|shows|displays|captures|depicts|features|presents)\s+/i,
    /^(?:a|the) (?:screenshot|screen capture) (?:of|from|shows|showing|displays|displaying)\s+/i,
    /^(?:a|the) YouTube video (?:is )?playing in (?:a|the) [\w -]{0,24}(?:browser|window)(?: window)?\.\s+/i,
    /^(?:a|the) web browser (?:window )?(?:displaying|showing)\s+/i,
    /^the (?:main|central) subject is\s+/i,
  ];

  function gist(description) {
    let text = description.trim();
    for (const opening of OPENINGS) {
      const rest = text.replace(opening, '');
      if (rest.length >= 40) text = rest;
    }
    return text.charAt(0).toUpperCase() + text.slice(1);
  }

  const nothingYet = image => (image.videoTitle ? `From the video “${image.videoTitle}”.` : 'Not described yet.');

  function writeText(card, image) {
    const line = card.querySelector('.card-description');
    // While searching: the words that were found, which may be in none of the rest.
    const found = state.search.trim() && state.found?.rank.get(image.hash)?.snippet;
    const text = textOf(image);
    const description = found || (text?.description && gist(text.description));
    line.classList.toggle('is-missing', !description);
    line.textContent = description || (text && !text.waiting ? nothingYet(image) : '');
  }

  /** Gets the words for the cards in the grid that have none yet. */
  async function fill() {
    const root = state.library?.root;
    if (!root || builder) return;
    if (textsOf !== root || texts.size > KEEP_TEXTS) {
      texts = new Map();
      textsOf = root;
    }
    const asked = new Map();
    for (const card of els.imageGrid.children) {
      const image = shown.get(card);
      if (image && !textOf(image)) asked.set(image.hash, stamp(image));
    }
    if (!asked.size) return;
    const into = texts;
    for (const [hash, of] of asked) into.set(hash, { stamp: of, waiting: true });
    let found = {};
    try {
      found = await api.getCardTexts(root, [...asked.keys()]);
    } catch (error) {
      for (const hash of asked.keys()) into.delete(hash);
      showToast(errorText(error));
      return;
    }
    for (const [hash, of] of asked) into.set(hash, { stamp: of, description: '', tags: [], ...found[hash] });
    if (into !== texts) return;
    for (const card of els.imageGrid.children) {
      const image = shown.get(card);
      if (image && asked.has(image.hash)) writeText(card, image);
    }
  }

  // --- Tooltips -----------------------------------------------------------------------------------

  /** Everything there is to read, whole. */
  function reading(image, title, look) {
    const text = textOf(image);
    const description = text?.description?.trim() || nothingYet(image);
    const body = pipeElement('div', 'tip-reading');
    markForBlur(body, image);
    body.append(pipeElement('p', 'tip-title', title), pipeElement('p', 'tip-description', description));
    const about = [text?.appOrSite, text?.location].filter(Boolean).join(' · ');
    if (about) body.append(pipeElement('p', 'tip-more', about));
    if (text?.tags?.length) {
      const tags = pipeElement('div', 'tip-tags');
      tags.append(...text.tags.slice(0, 10).map(tag => pipeElement('span', '', tag)));
      body.append(tags);
    }
    if (!look.enter) return [body, pipeElement('p', 'tip-hint', 'Click to read all')];
    const actions = pipeElement('div', 'tip-actions');
    const act = (name, run) => {
      const button = pipeElement('button', '', name);
      button.type = 'button';
      button.addEventListener('click', run);
      actions.append(button);
      return button;
    };
    act('Read all', () => {
      tips.hide();
      imageViewer.read(state.virtualImages, image);
    });
    const copy = act('Copy', () => { copy.textContent = copyText(`${title}\n\n${description}`) ? 'Copied' : 'Could not copy'; });
    return [body, actions];
  }

  /** Not `navigator.clipboard`: in WebView2 that stops to ask for permission. */
  function copyText(text) {
    const field = pipeElement('textarea', 'copy-field');
    field.value = text;
    document.body.append(field);
    field.select();
    const done = document.execCommand('copy');
    field.remove();
    return done;
  }

  /** The measurements, as lines `tips` makes a table of. */
  const facts = image => [
    `Date: ${new Date(image.modifiedMs).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' })}`,
    `File: ${image.name}`,
    `Size: ${formatBytes(image.size)}`,
    image.sourceFolder && `Folder: ${image.sourceFolder}`,
    imageTypes.has(image, 'private') && `Keep off servers: ${imageTypes.privateBadge(image).replace(/^.*🔒 /u, '')}`,
    // Not how long the description is: it is right there on the card.
    ...analysisSummary(image).filter(line => !line.startsWith('Description:')),
  ].filter(Boolean).join('\n');

  // --- The card -----------------------------------------------------------------------------------

  function build(image) {
    const card = pipeElement('article', 'image-card');
    const part = selector => card.querySelector(selector);
    const byType = imageTypes.inUse();
    markForBlur(card, image);
    card.classList.toggle('with-finds', byType && imageTypes.inFinds());
    card.innerHTML = `
      <div class="thumbnail"><img class="thumb-image" alt="" loading="lazy"></div>
      ${QUICK}
      <div class="card-main">
        <div class="card-text"><span class="file-title"></span><span class="card-description"></span></div>
        <div class="card-foot">
          <div class="file-meta"><span class="meta-when"><span class="meta-day"></span><span class="meta-time"></span></span><span class="meta-size"></span><span class="meta-labels"></span></div>
          <div class="card-controls"><select class="category-select" aria-label="Category"></select></div>
        </div>
      </div>
    `;
    shown.set(card, image);

    part('.thumb-image').src = api.getFileUrl(image.thumbnailPath || image.path);

    const sorted = state.currentView === 'imageSet' && state.imageSet.sorted?.[image.hash];
    const given = sorted?.title || image.title;
    const title = part('.file-title');
    title.textContent = given || image.name;
    title.classList.toggle('is-generated', !!given);
    if (sorted) {
      title.after(pipeElement('span', 'sorted-line', [sorted.type, sorted.topic, sorted.place, PEOPLE_LABELS[sorted.people]].filter(Boolean).join(' · ')));
    }
    writeText(card, image);
    tips.rich(part('.card-text'), look => reading(image, given || image.name, look), { beside: card, wait: READ_MS });

    const [day, ...time] = formatDate(image.modifiedMs).split(', ');
    part('.meta-day').textContent = day;
    part('.meta-time').textContent = time.map(text => `, ${text}`).join('');
    part('.meta-size').textContent = formatBytes(image.size);
    // Safe is what most of them are, so only another level is worth the room.
    const level = byType ? image.level || 'not checked' : image.rating;
    const levelName = level === 'refused' ? '⚠ possible refusal' : byType ? imageTypes.levelName(level) : RATING_LABELS[level];
    part('.meta-labels').textContent = [
      byType ? image.type || 'Not sorted yet' : image.category || 'Unclassified', level !== 'safe' && levelName,
    ].filter(Boolean).join(' · ');
    if (imageTypes.has(image, 'private')) part('.meta-when').before(pipeElement('span', 'meta-lock', '🔒'));
    tips.rich(part('.file-meta'), () => facts(image), { beside: card });

    const select = part('.category-select');
    if (byType) {
      imageTypes.fillPickers(select, image);
    } else {
      fillCategorySelect(select, image.category);
      select.disabled = state.analyzing;
      select.addEventListener('change', () => assignCategory(image.hash, select.value || null));
    }

    wire(card, image, {
      read: part('[data-do="read"]'), open: part('[data-do="open"]'), show: part('[data-do="show"]'),
      move: part('[data-do="move"]'), text: part('.card-text'),
    });
    return card;
  }

  /** What a card does, whatever it looks like: its buttons, a click on the picture or the text, dragging. */
  function wire(card, image, { read, open, show, move, text }) {
    card.dataset.hash = image.hash;
    card.dataset.path = image.path;
    card.dataset.name = image.name;
    read.addEventListener('click', () => imageViewer.read(state.virtualImages, image));
    open.addEventListener('click', () => openImage(image.path));
    show.addEventListener('click', () => revealImage(image.path));
    move?.addEventListener('click', () => openMoveDialog(image));
    card.addEventListener('pointerdown', event => startPointerDrag(event, card));
    // By where it landed: the press is captured by the card for dragging, so the click is the card's as well.
    const on = (element, event) => {
      const at = element?.getBoundingClientRect();
      return !!at && event.clientX >= at.left && event.clientX <= at.right && event.clientY >= at.top && event.clientY <= at.bottom;
    };
    card.addEventListener('click', event => {
      if (state.cardWasDragged || event.target.closest('button, select')) return;
      if (on(card.querySelector('.thumbnail'), event)) imageViewer.open(state.virtualImages, image);
      else if (on(text, event)) imageViewer.read(state.virtualImages, image);
    });
  }

  return {
    build: image => (builder || build)(image),
    wire,
    fill,
    gist,
    get wide() { return wide; },
    /** `name` is what the stylesheet goes by. */
    setLayout(name, { tiles = 1, build: other = null } = {}) {
      document.body.dataset.cards = name;
      wide = tiles;
      builder = other;
      state.cardHeight = null;
      if (state.library) renderImages();
    },
  };
})();

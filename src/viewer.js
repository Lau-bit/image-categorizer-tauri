// The in-app image viewer. Clicking a thumbnail opens it; dragging the opened image past the edge of the
// app turns it into a floating window (`float_window.rs`). Dragging a thumbnail that is not open is a
// different gesture and stays what it was: filing the image into a category.
const imageViewer = (() => {
  const byId = id => document.getElementById(id);
  const box = byId('image-viewer');
  const picture = byId('viewer-image');
  const analysis = byId('viewer-analysis');
  const api = window.categorizerAPI;
  let images = [];
  let index = -1;
  let drag = null;
  // The analysis beside the picture. `keepReading` is the button's own state, which the next image opened
  // starts with; "Read all" on a card shows it for that visit only.
  let reading = false;
  let keepReading = false;

  const isOpen = () => !box.classList.contains('hidden');
  const current = () => images[index];

  function show(at, steppedTo) {
    index = at;
    const image = current();
    settle();
    picture.style.visibility = 'hidden';
    picture.dataset.fallback = image.thumbnailPath || '';
    // Opening one is asking to see it. Stepping onto the next is not, so there the blur still counts, on
    // the text as well: it says what the picture shows.
    markForBlur(picture, steppedTo && image);
    markForBlur(analysis, steppedTo && image);
    picture.src = api.getFileUrl(image.path);
    byId('viewer-name').textContent = image.name;
    byId('viewer-count').textContent = images.length > 1 ? `${index + 1} of ${images.length}` : '';
    byId('viewer-previous').disabled = index === 0;
    byId('viewer-next').disabled = index === images.length - 1;
    void write(image);
  }

  function open(list, image, toRead = false) {
    images = list.includes(image) ? list : [image];
    box.classList.remove('hidden');
    setReading(toRead || keepReading);
    show(images.indexOf(image), false);
    // Reading about it is not asking to see it: a picture the blur covers stays covered.
    if (toRead) markForBlur(picture, image);
  }

  const read = (list, image) => open(list, image, true);

  function setReading(on) {
    reading = on;
    box.classList.toggle('is-reading', on);
    byId('viewer-read').setAttribute('aria-pressed', String(on));
  }

  function toggleReading() {
    keepReading = !reading;
    setReading(keepReading);
    markForBlur(analysis, null);
    if (reading) void write(current());
  }

  const words = value => (value || '').replaceAll('_', ' ');

  /** Fills the analysis, whole. */
  async function write(image) {
    if (!reading) return;
    analysis.scrollTop = 0;
    analysis.replaceChildren(pipeElement('p', 'viewer-analysis-note', 'Loading…'));
    let found;
    try {
      found = await api.getImageDetails(state.library.root, image.hash);
    } catch (error) {
      if (current() === image) analysis.replaceChildren(pipeElement('p', 'viewer-analysis-note', errorText(error)));
      return;
    }
    if (current() !== image || !reading) return;   // stepped on, or closed, since
    const { labels, facts } = found;
    const list = pipeElement('dl', 'viewer-analysis-facts');
    const line = (name, value) => { if (value) list.append(pipeElement('dt', '', name), pipeElement('dd', '', value)); };
    line('Rating', RATING_LABELS[image.rating] || 'Not rated yet');
    line('Type', image.type);
    line('Topic', labels.topic);
    line('Place', labels.place || found.location);
    line('People', PEOPLE_LABELS[labels.people]);
    line('App or site', found.appOrSite);
    line('Window title', found.windowTitle);
    line('Video', image.videoTitle);
    line('Tags', found.tags.join(', '));
    line('Bare', facts?.bare_parts.map(words).join(', '));
    line('File', image.relativePath);
    const section = (title, text) => [pipeElement('h3', '', title), pipeElement('p', '', text)];
    analysis.replaceChildren(
      pipeElement('h2', '', image.title || image.name),
      ...section('Description', found.description.trim() || 'Not described yet.'),
      list,
      ...section('Text on screen', found.text.trim() || (image.ocrTextChars == null ? 'Not extracted yet.' : 'No text found.')),
      ...section('Checks', analysisSummary(image).join('\n')),
    );
  }

  function close() {
    if (!isOpen()) return;
    settle();
    box.classList.add('hidden');
    picture.removeAttribute('src');
    images = [];
    index = -1;
  }

  function step(by) {
    const to = index + by;
    if (to >= 0 && to < images.length) show(to, true);
  }

  /** Puts the image back in the middle and forgets any drag. */
  function settle() {
    drag = null;
    picture.style.transform = '';
    picture.classList.remove('dragging');
  }

  async function float(grab) {
    const image = current();
    const at = picture.getBoundingClientRect();
    if (!image || !at.width) return;
    try {
      await api.floatImage({
        path: image.path, fallback: image.thumbnailPath || null, name: image.name,
        x: at.left, y: at.top, width: at.width, height: at.height, grab,
      });
      // Only if it is still the one that floated away: the window takes a moment to open.
      if (current() === image) close();
    } catch (error) {
      settle();
      showToast(errorText(error));
    }
  }

  picture.addEventListener('load', () => { picture.style.visibility = ''; });
  picture.addEventListener('error', () => {
    const { fallback } = picture.dataset;
    picture.dataset.fallback = '';
    if (fallback) picture.src = api.getFileUrl(fallback);
    else if (isOpen() && picture.hasAttribute('src')) {
      close();
      showToast('This image cannot be shown.');
    }
  });

  picture.addEventListener('pointerdown', event => {
    if (event.button !== 0) return;
    const at = picture.getBoundingClientRect();
    drag = {
      x: event.clientX, y: event.clientY, moved: false, left: false,
      grab: [(event.clientX - at.left) / at.width, (event.clientY - at.top) / at.height],
    };
    picture.setPointerCapture(event.pointerId);
  });
  picture.addEventListener('pointermove', event => {
    if (!drag || drag.left) return;
    const [dx, dy] = [event.clientX - drag.x, event.clientY - drag.y];
    if (!drag.moved && Math.hypot(dx, dy) < 6) return;
    drag.moved = true;
    picture.classList.add('dragging');
    picture.style.transform = `translate(${dx}px, ${dy}px)`;
    if (event.clientX < 0 || event.clientY < 0 || event.clientX >= innerWidth || event.clientY >= innerHeight) {
      drag.left = true;
      void float(drag.grab);
    }
  });
  const release = () => { if (drag && !drag.left) settle(); };
  picture.addEventListener('pointerup', release);
  picture.addEventListener('pointercancel', release);

  box.addEventListener('click', event => { if (event.target === box) close(); });
  byId('viewer-read').addEventListener('click', toggleReading);
  byId('viewer-close').addEventListener('click', close);
  byId('viewer-float').addEventListener('click', () => void float(null));
  byId('viewer-previous').addEventListener('click', () => step(-1));
  byId('viewer-next').addEventListener('click', () => step(1));

  // Capture phase: while an image is open, Escape and the arrows are the viewer's before anyone else's.
  window.addEventListener('keydown', event => {
    if (!isOpen() || event.ctrlKey || event.metaKey || event.shiftKey) return;
    const by = { ArrowLeft: -1, ArrowRight: 1 }[event.key];
    if (event.altKey) {
      if (by) close();   // Alt+arrow is Back/Forward: let it through, to a view this image is not part of.
      return;
    }
    if (event.key === 'Escape') close();
    else if (by) step(by);
    else return;
    event.preventDefault();
    event.stopPropagation();
  }, true);

  return { open, read, close, isOpen };
})();

// The in-app image viewer. Clicking a thumbnail opens it, a double-click on the opened image closes it, and
// the wheel zooms. Dragging moves a zoomed image around; one shown whole can be dragged past the edge of the
// app, which turns it into a floating window (`float_window.rs`). Dragging a thumbnail that is not open is a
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
  // Zoom and pan. 1 is the whole picture; x and y are how far its middle has moved from there, as a share of
  // the picture's own size at 1, so that a new window size changes nothing.
  const MAX_ZOOM = 20;
  const WHOLE = { scale: 1, x: 0, y: 0 };
  let view = WHOLE;
  // Clicks on the opened picture in a row, without a drag among them.
  let clicks = 0;
  let closedByClick = false;

  const isOpen = () => !box.classList.contains('hidden');
  const current = () => images[index];

  function show(at, steppedTo) {
    index = at;
    const image = current();
    clicks = 0;
    look(WHOLE);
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

  /** Forgets any drag, and puts an image that was on its way out of the app back. */
  function settle() {
    drag = null;
    picture.classList.remove('dragging');
    look(view);
  }

  /** Shows the picture at this zoom, moved only so far that it still covers the place it has at 1. */
  function look({ scale, x, y }) {
    const reach = (scale - 1) / 2;
    const within = value => Math.max(-reach, Math.min(reach, value));
    view = { scale, x: within(x), y: within(y) };
    const zoomed = scale > 1;
    picture.style.transform = zoomed ? `translate(${view.x * 100}%, ${view.y * 100}%) scale(${scale})` : '';
    box.classList.toggle('is-zoomed', zoomed);
    byId('viewer-whole').classList.toggle('hidden', !zoomed);
    const tip = zoomed
      ? 'Drag to move around, double-click to close.'
      : 'Scroll to zoom, double-click to close. Drag it out of the app to keep it floating on top.';
    if (picture.dataset.does !== tip) picture.title = picture.dataset.does = tip;
  }

  /** Zooms so that what is at this point of the window stays there; without one, around the middle. */
  function zoom(by, clientX, clientY) {
    const at = picture.getBoundingClientRect();
    if (!at.width || (drag?.moved && !drag.pans)) return;
    let scale = Math.max(1, Math.min(MAX_ZOOM, view.scale * by));
    if (scale < 1.001) scale = 1;   // zooming in and back out leaves a rounding error
    const move = (client, start, size) => (client == null ? 0 : (client - start - size / 2) / size * (view.scale - scale));
    look({ scale, x: view.x + move(clientX, at.left, at.width), y: view.y + move(clientY, at.top, at.height) });
  }

  /** Brings the point the picture was taken hold of (0..1 each way) under the pointer. */
  function pan(clientX, clientY, [grabX, grabY]) {
    const at = picture.getBoundingClientRect();
    look({
      scale: view.scale,
      x: view.x + ((clientX - at.left) / at.width - grabX) * view.scale,
      y: view.y + ((clientY - at.top) / at.height - grabY) * view.scale,
    });
  }

  async function float(grab) {
    const image = current();
    // The Float button takes the whole picture, whatever part of it is on screen.
    if (!grab) look(WHOLE);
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
      x: event.clientX, y: event.clientY, moved: false, left: false, pans: view.scale > 1,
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
    if (drag.pans) {
      pan(event.clientX, event.clientY, drag.grab);
      return;
    }
    picture.style.transform = `translate(${dx}px, ${dy}px)`;
    if (event.clientX < 0 || event.clientY < 0 || event.clientX >= innerWidth || event.clientY >= innerHeight) {
      drag.left = true;
      void float(drag.grab);
    }
  });
  const release = () => {
    if (!drag || drag.left) return;
    if (drag.moved) clicks = -1;   // the click that ends a drag is none
    settle();
  };
  picture.addEventListener('pointerup', release);
  picture.addEventListener('pointercancel', release);

  // Both clicks have to be on the opened picture: a double-click on a thumbnail has its second one here too.
  picture.addEventListener('click', () => { clicks += 1; });
  picture.addEventListener('dblclick', () => { if (clicks >= 2) closeByClick(); });
  box.addEventListener('click', event => { if (event.target === box && event.detail < 2) closeByClick(); });
  function closeByClick() {
    close();
    closedByClick = true;
  }
  // One click more in the same place would land on whatever is under the viewer, and open that.
  window.addEventListener('click', event => {
    if (event.detail < 2) closedByClick = false;
    else if (closedByClick) event.stopPropagation();
  }, true);

  box.addEventListener('wheel', event => {
    if (analysis.contains(event.target)) return;
    event.preventDefault();
    tips.hide();
    zoom(Math.exp(-event.deltaY * 0.0012), event.clientX, event.clientY);
  }, { passive: false });

  byId('viewer-whole').addEventListener('click', () => look(WHOLE));
  byId('viewer-read').addEventListener('click', toggleReading);
  byId('viewer-close').addEventListener('click', close);
  byId('viewer-float').addEventListener('click', () => void float(null));
  byId('viewer-move').addEventListener('click', () => openMoveDialog(current()));
  byId('viewer-previous').addEventListener('click', () => step(-1));
  byId('viewer-next').addEventListener('click', () => step(1));

  // Capture phase: while an image is open, these keys are the viewer's before anyone else's.
  window.addEventListener('keydown', event => {
    // Where + is typed with Shift, it is still +.
    if (!isOpen() || event.ctrlKey || event.metaKey || (event.shiftKey && event.key !== '+')) return;
    // A dialog over the viewer has the keys: a folder name can hold a C or a 0.
    if (document.body.classList.contains('dialog-open')) return;
    const by = { ArrowLeft: -1, ArrowRight: 1 }[event.key];
    if (event.altKey) {
      if (by) close();   // Alt+arrow is Back/Forward: let it through, to a view this image is not part of.
      return;
    }
    if (event.key === 'Escape') close();
    else if (by) step(by);
    else if (event.key === '+') zoom(1.25);
    else if (event.key === '-') zoom(1 / 1.25);
    else if (['0', 'c', 'C'].includes(event.key)) look(WHOLE);
    else return;
    event.preventDefault();
    event.stopPropagation();
  }, true);

  /** An open image has another name or folder now. The picture is the same, so it stays as it is. */
  function renamed(image) {
    if (!isOpen() || current() !== image) return;
    byId('viewer-name').textContent = image.name;
    void write(image);
  }

  return { open, read, close, isOpen, renamed };
})();

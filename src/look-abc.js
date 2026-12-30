// The ABC tests of how the image cards and the tooltips look. Temporary: when a letter has won, its half goes, and
// with both done this file, look-abc.css, abc-test.js and their tags in index.html. Of the card that lost,
// `.analysis-summary` in startPointerDrag (renderer.js) goes too.
'use strict';

(() => {
  // The card as it was before this test.
  function cardBefore(image) {
    const card = pipeElement('article', 'image-card');
    markForBlur(card, image);
    card.classList.toggle('by-type', imageTypes.inUse());
    card.classList.toggle('with-finds', imageTypes.inUse() && imageTypes.inFinds());
    card.innerHTML = `
      <div class="thumbnail">
        <img class="thumb-image" alt="" loading="lazy">
      </div>
      <div class="card-main">
        <div class="file-title"></div>
        <div class="file-meta"></div>
        <div class="analysis-box">
          <div class="analysis-summary"></div>
          <button class="read-all-button" type="button">Read all</button>
        </div>
        <div class="card-controls">
          <select class="category-select"></select>
        </div>
        <div class="card-actions">
          <button class="button compact ghost open-button" type="button">Open</button>
          <button class="button compact ghost reveal-button" type="button">Show</button>
        </div>
      </div>
    `;
    const part = selector => card.querySelector(selector);
    part('.thumb-image').src = window.categorizerAPI.getFileUrl(image.thumbnailPath || image.path);
    part('.file-title').textContent = image.title || image.name;
    part('.file-title').classList.toggle('is-generated', !!image.title);
    part('.file-title').title = [image.title, image.name].filter(Boolean).join('\n');
    const folder = image.sourceFolder ? ` · ${image.sourceFolder}` : '';
    const rating = image.rating ? ` · ${RATING_LABELS[image.rating]}` : '';
    part('.file-meta').textContent = `${formatDate(image.modifiedMs)} · ${formatBytes(image.size)}${folder}${rating}${imageTypes.privateBadge(image)}`;
    part('.file-meta').title = part('.file-meta').textContent;
    part('.analysis-summary').textContent = analysisSummary(image).join('\n');
    const select = part('.category-select');
    if (imageTypes.inUse()) {
      imageTypes.fillPickers(select, image);
    } else {
      fillCategorySelect(select, image.category);
      select.addEventListener('change', () => assignCategory(image.hash, select.value || null));
    }
    cards.wire(card, image, { read: part('.read-all-button'), open: part('.open-button'), show: part('.reveal-button') });
    return card;
  }

  const strips = document.createElement('div');
  strips.className = 'abc-strips';
  document.body.append(strips);
  const take = () => strips.append(document.body.querySelector(':scope > .abc-test'));

  abcTest({
    id: 'cards',
    title: 'Image cards',
    options: [
      { id: 'foot', name: 'Description, pickers under it' },
      { id: 'line', name: 'Description, one line under it' },
      { id: 'side', name: 'Picture beside the text', tiles: 2.1 },
      { id: 'before', name: 'As before', build: cardBefore },
    ],
    card: { width: 130 },
    use: option => cards.setLayout(option.id, option),
  });
  take();

  abcTest({
    id: 'tips',
    title: 'Tooltips',
    options: [
      { id: 'panel', name: 'Panel, can be entered', enter: true },
      { id: 'glass', name: 'Glass, can be entered', enter: true },
      { id: 'slim', name: 'Light, at the pointer', follow: true },
    ],
    card: { width: 130 },
    use: ({ id, enter = false, follow = false }) => tips.setLook({ name: id, enter, follow }),
    tryOut: () => {
      const text = [...document.querySelectorAll('.card-text')].find(element => element.getBoundingClientRect().top > 120);
      if (text) tips.demo(text);
    },
  });
  take();

  // Their room comes off the bottom of the page.
  new ResizeObserver(() => {
    document.body.style.paddingBottom = strips.offsetHeight ? `${strips.offsetHeight}px` : '';
    state.cardHeight = null;
    if (state.library) renderImages();
  }).observe(strips);
})();

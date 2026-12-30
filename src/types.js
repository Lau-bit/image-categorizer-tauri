// The types images are sorted by, in the sidebar and on the cards, and the window that changes them: rename,
// merge, split, add, with a look at what would move and one step back after another. Loaded after renderer.js.
//
// The labels are the ones every viewer reads. The older categories go on underneath, because the rules that
// decide text amount, K-pop and NSFW levels still write them, but nothing here is listed by them any more.
const imageTypes = (() => {
  const api = window.categorizerAPI;
  const byId = id => document.getElementById(id);
  const LEVELS = [
    ['guest safe', 'Guest safe'], ['safe', 'Safe'], ['suggestive', 'Suggestive'], ['nudity', 'Nudity'],
    ['explicit', 'Explicit'], ['unsure', 'Unsure'], ['not checked', 'Not fully checked'],
  ];
  const BY_HAND = LEVELS.slice(0, 5);
  // Say something neither a type nor a level does. Whether an analysis skips them is ticked at the older
  // category of the same name; blank images are always skipped.
  const MARKS = [['low quality', 'Low quality'], ['blank', 'Blank'], ['previously pinned', 'Previously pinned']];
  // Found in the text of text-heavy images (private_info.rs). "none" is only ever set by hand.
  const ANY = '*';
  const MONEY = [
    ['bank', 'Bank'], ['payment', 'Payments'], ['invoice', 'Invoices'], ['tax or salary', 'Tax & salary'],
    ['trading', 'Trading'], ['benefit', 'Benefits'],
  ];
  const PRIVATE = [['credentials', 'Passwords & keys'], ['banking', 'Banking'], ['identity', 'Identity']];
  const has = (image, field) => !!image[field] && image[field] !== 'none';
  const privateBadge = image => (has(image, 'private') ? ` · 🔒 ${PRIVATE.find(([key]) => key === image.private)?.[1] || image.private}` : '');
  const inFinds = () => state.currentView === 'label' && ['money', 'private'].includes(state.currentLabel.field);
  const labelName = (field, value) => {
    if (value === 'none') return field === 'money' ? 'Not my money' : 'Nothing risky';
    const names = { level: LEVELS, mark: MARKS, money: MONEY, private: PRIVATE }[field] || [];
    return names.find(([key]) => key === value)?.[1] || value;
  };
  const KPOP = 'K-pop';
  const UNSORTED = 'Unsorted';
  // Sorting reads stored text: about 330 images a minute.
  const PER_MINUTE = 330;

  const types = () => state.library?.types || [];
  const inUse = () => types().length > 0;
  const levelName = value => LEVELS.find(([key]) => key === value)?.[1] || value;
  const make = pipeElement;
  const button = (text, className, onClick) => {
    const element = make('button', `button ${className}`, text);
    element.type = 'button';
    element.addEventListener('click', onClick);
    return element;
  };

  // --- Sidebar -------------------------------------------------------------------------------

  function counts(field) {
    const found = new Map();
    for (const image of imagesInIncludedSourceFolders()) {
      const value = image[field] || '';
      found.set(value, (found.get(value) || 0) + 1);
    }
    return found;
  }

  function labelRow(field, value, name, count) {
    const row = make('div', 'category-row label-row');
    row.dataset.labelField = field;
    row.dataset.labelValue = value;
    const item = make('button', 'category-item');
    item.type = 'button';
    item.classList.toggle('active', state.currentView === 'label' && state.currentLabel.field === field && state.currentLabel.value === value);
    const pill = make('span', 'count-pill');
    setCountPill(pill, count, `label:${field}:${value}`);
    item.append(make('span', 'category-name', name), pill);
    item.addEventListener('click', () => select({ field, value, name }));
    row.append(item);
    return row;
  }

  // The older list, folded away once there are types. Its rows stay whole: what an analysis leaves out is
  // still picked by them.
  function renderSidebar() {
    const lists = byId('label-lists');
    const older = byId('older-categories');
    lists.classList.toggle('hidden', !inUse());
    older.classList.toggle('is-older', inUse());
    byId('older-categories-title').textContent = inUse() ? 'Older categories' : 'Categories';
    if (!inUse()) {
      older.open = true;
      return;
    }
    if (!older.dataset.folded) {
      older.dataset.folded = 'yes';
      older.open = false;
    }
    const byType = counts('type');
    byId('type-list').replaceChildren(...types().map(kind => labelRow('type', kind.name, kind.name, byType.get(kind.name) || 0)));
    const byLevel = counts('level');
    byId('level-list').replaceChildren(...LEVELS.filter(([key]) => byLevel.get(key)).map(([key, name]) => labelRow('level', key, name, byLevel.get(key))));
    const byMark = counts('mark');
    byId('mark-list').replaceChildren(...MARKS.map(([key, name]) => labelRow('mark', key, name, byMark.get(key) || 0)));
    const byMoney = counts('money');
    const allMoney = MONEY.reduce((sum, [key]) => sum + (byMoney.get(key) || 0), 0);
    byId('money-list').replaceChildren(
      labelRow('money', ANY, 'All money pages', allMoney),
      ...MONEY.map(([key, name]) => labelRow('money', key, name, byMoney.get(key) || 0)),
    );
    const byPrivate = counts('private');
    const cleared = byPrivate.get('none');
    byId('private-list').replaceChildren(
      ...PRIVATE.map(([key, name]) => labelRow('private', key, name, byPrivate.get(key) || 0)),
      ...(cleared ? [labelRow('private', 'none', labelName('private', 'none'), cleared)] : []),
    );
    byId('edit-types-button').disabled = state.analyzing;
  }

  function select(label) {
    cancelPointerDrag();
    pushNavEntry(navEntry('label', { label }));
    state.currentView = 'label';
    state.currentCategory = null;
    state.currentLabel = label;
    render();
  }

  // --- Setting labels by hand ------------------------------------------------------------------

  async function setLabel(hashes, field, value) {
    const root = state.library?.root;
    if (!root || !value) return;
    try {
      await inTurn(`by hand:${root}`, () => api.setLabel(root, hashes, field, value));
      setOnImages(root, hashes, { [field]: value });
      showToast(`${hashes.length === 1 ? 'Set' : `${formatCount(hashes.length)} images set`} to ${labelName(field, value)}`);
      render();
      // The K-pop rules learn a video's title from a frame that was filed there by hand.
      if (field === 'type' && types().find(kind => kind.name === value)?.key === KPOP) {
        await inLibraryTurn(root, () => api.categorizeImages(root, hashes, KPOP));
      }
    } catch (error) {
      showToast(errorText(error));
      render();
    }
  }

  /** The two pickers on a card. */
  function fillPickers(select, image) {
    const picker = (field, options, title) => {
      const element = make('select', 'category-select');
      element.setAttribute('aria-label', title);
      element.append(...options);
      element.disabled = state.analyzing;
      element.addEventListener('change', () => void setLabel([image.hash], field, element.value));
      return element;
    };
    const kinds = types().map(kind => new Option(kind.name, kind.name, false, kind.name === image.type));
    if (!image.type) kinds.unshift(new Option('Not sorted yet', '', true, true));
    const levels = BY_HAND.map(([key, name]) => new Option(name, key, false, key === image.level));
    if (!BY_HAND.some(([key]) => key === image.level)) levels.unshift(new Option(levelName(image.level || 'not checked'), '', true, true));
    const pickers = [picker('type', kinds, 'Type'), picker('level', levels, 'NSFW level')];
    // In the lists where a wrong answer shows up, and there on every card: the grid counts on equal heights.
    if (inFinds()) {
      for (const [field, list, title] of [['money', MONEY, 'Money page'], ['private', PRIVATE, 'Keep off servers']]) {
        const options = [...list.map(([key]) => key), 'none'].map(key => new Option(labelName(field, key), key, false, key === image[field]));
        if (!image[field]) options.unshift(new Option('–', '', true, true));
        pickers.push(picker(field, options, title));
      }
    }
    select.replaceWith(...pickers);
  }

  /** The labels alone, without looking through the folders again. */
  async function reload() {
    const root = state.library?.root;
    if (!root) return;
    const { found, later } = await readLibrary(root, () => api.getLabels(root));
    const library = state.library;
    if (library?.root !== root) return;
    library.types = found.types;
    for (const image of library.images) {
      [image.type, image.level, image.title, image.mark, image.private, image.money] = found.labels[image.hash] || Array(6).fill(null);
    }
    for (const change of later) patchImages(library.images, change);
    if (state.currentView === 'label' && state.currentLabel.field === 'type' && !types().some(kind => kind.name === state.currentLabel.value)) selectAll();
  }

  // --- The window ------------------------------------------------------------------------------

  const dialog = byId('types-dialog');
  const body = byId('types-body');
  let overview = null;
  let overviewOf = null;
  let busy = '';
  // What is being filled in: { kind: 'rename' | 'merge' | 'add' | 'topic', ... }. Kept while the images of a
  // preview are looked at, so the window opens again where it was.
  let form = null;
  let topicSearch = '';

  const typeByKey = key => overview?.list.find(kind => kind.key === key);
  const imagesOf = name => overview?.types.find(([other]) => other === name)?.[1] || [];

  async function open() {
    if (overviewOf !== state.library?.root) overview = form = null;
    openDialog(dialog);
    draw();
    await load();
  }

  function close() {
    dialog.close();
  }

  async function load() {
    const root = state.library?.root;
    try {
      const found = await api.getSortingOverview(root);
      if (state.library?.root !== root) return;
      overview = state.sorting = found;
      overviewOf = root;
    } catch (error) {
      showToast(errorText(error), { sticky: true });
    }
    draw();
  }

  async function work(what, action) {
    if (busy) return;
    busy = what;
    draw();
    try {
      await action();
    } catch (error) {
      showToast(errorText(error), { sticky: true });
    }
    busy = '';
    draw();
  }

  const changeTypes = edit => work('Saving…', async () => {
    const said = await api.editTypes(state.library.root, edit);
    form = null;
    await Promise.all([reload(), load()]);
    render();
    showToast(said);
  });

  const undo = () => work('Undoing…', async () => {
    const said = await api.undoTypeEdit(state.library.root);
    form = null;
    await Promise.all([reload(), load()]);
    render();
    showToast(`Undone: ${said}`);
  });

  async function look(title, hashes) {
    close();
    await showSorted(title, hashes);
  }

  /** Runs as the second half of Describe does: same progress line, same Stop button. */
  async function sortNow() {
    if (state.analyzing) return;
    close();
    state.analysisQueue = [{ type: 'vision', force: false, sortOnly: true }];
    setInteractionsLocked(true);
    await runNextInQueue();
  }

  const field = (label, element) => {
    const box = make('label', 'types-field');
    box.append(make('span', null, label), element);
    return box;
  };
  const input = (key, placeholder, tag = 'input') => {
    const element = make(tag, 'dialog-input');
    element.value = form[key] || '';
    element.placeholder = placeholder;
    if (tag === 'textarea') element.rows = 2;
    element.addEventListener('input', () => {
      form[key] = element.value;
      // What was tried no longer holds, and a topic's note and button say what the new name does.
      if (form.tried || form.kind === 'topic') {
        form.tried = null;
        draw({ keepFocus: true });
      }
    });
    element.dataset.key = key;
    return element;
  };
  const actions = (...elements) => {
    const row = make('div', 'dialog-actions');
    row.append(button('Cancel', 'secondary compact', () => { form = null; draw(); }), ...elements);
    return row;
  };
  const images = count => `${formatCount(count)} ${count === 1 ? 'image' : 'images'}`;
  const minutes = count => `about ${formatCount(Math.max(1, Math.round(count / PER_MINUTE)))} min`;

  function renameForm() {
    const kind = typeByKey(form.key);
    const save = button('Save', 'compact', () => void changeTypes({ kind: 'rename', key: form.key, name: form.name, covers: form.covers }));
    return [
      field('Name', input('name', 'Name')),
      field('What belongs in it. The model sorts new images by this.', input('covers', '', 'textarea')),
      make('p', 'pipe-note', `${images(imagesOf(kind.name).length)} will be listed under the new name, here and in every viewer.`),
      actions(save),
    ];
  }

  function mergeForm() {
    const kind = typeByKey(form.key);
    const into = make('select', 'dialog-input');
    into.append(...overview.list.filter(other => other.key !== form.key).map(other => new Option(other.name, other.key, false, other.key === form.into)));
    form.into = into.value;
    into.addEventListener('change', () => { form.into = into.value; draw(); });
    const hashes = imagesOf(kind.name);
    const target = typeByKey(form.into);
    return [
      field(`Merge ${kind.name} into`, into),
      make('p', 'pipe-note', `${images(hashes.length)} would move, which makes ${formatCount(hashes.length + imagesOf(target.name).length)} in ${target.name}. Topics and titles stay.`),
      actions(
        button('Show the images', 'secondary compact', () => void look(kind.name, hashes)),
        button('Merge', 'compact', () => void changeTypes({ kind: 'merge', key: form.key, into: form.into })),
      ),
    ];
  }

  function addForm() {
    const from = make('div', 'types-from');
    for (const kind of overview.list) {
      const box = make('label');
      const tick = Object.assign(make('input'), { type: 'checkbox', checked: form.from.includes(kind.key) });
      tick.addEventListener('change', () => {
        form.from = overview.list.map(other => other.key).filter(key => (key === kind.key ? tick.checked : form.from.includes(key)));
        form.tried = null;
        draw({ keepFocus: true });
      });
      box.append(tick, ` ${kind.name}`);
      from.append(box);
    }
    const total = form.from.reduce((sum, key) => sum + imagesOf(typeByKey(key)?.name).length, 0);
    // Read when a button is pressed: typing does not draw this again.
    const wanted = () => ({ name: form.name || '', covers: form.covers || '', topic: form.topic || '', from: form.from });
    const parts = [
      field('Name', input('name', 'For example Aviation')),
      field('What belongs in it. The model sorts by this.', input('covers', 'For example: aircraft, airports, cockpits and flight simulators', 'textarea')),
      field('What its topics say (optional)', input('topic', 'For example: the kind of aircraft')),
      make('p', 'types-field-title', 'Take images from'),
      from,
    ];
    if (form.tried) {
      const { asked, of, moved } = form.tried;
      const share = asked ? moved.length / asked : 0;
      parts.push(make('p', 'pipe-note is-result', `${moved.length} of ${asked} tried would move: about ${formatCount(Math.round(share * of))} of ${formatCount(of)}.`));
    } else {
      parts.push(make('p', 'pipe-note', total
        ? `The model would go through ${images(total)}, ${minutes(total)}. An image moves to the new type or stays exactly as it is.`
        : 'With nothing ticked, only images still to come can get this type.'));
    }
    const add = sortToo => work('Adding…', async () => {
      const said = await api.editTypes(state.library.root, { kind: 'add', ...wanted() });
      form = null;
      await Promise.all([reload(), load()]);
      render();
      showToast(said);
      if (sortToo) await sortNow();
    });
    const row = [];
    if (total) {
      row.push(button(form.tried ? 'Try again' : 'Try it on 64', 'secondary compact', () => void work('Asking the model…', async () => {
        const tried = await api.tryType(state.library.root, wanted());
        if (form) form.tried = tried;
      })));
    }
    if (form.tried?.moved.length) row.push(button('Show them', 'secondary compact', () => void look(`Would move to ${form.name}`, form.tried.moved)));
    row.push(button(total ? 'Add, sort tonight' : 'Add', `compact${total ? ' secondary' : ''}`, () => void add(false)));
    if (total) row.push(button('Add and sort now', 'compact', () => void add(true)));
    parts.push(actions(...row));
    return parts;
  }

  function topicForm() {
    const count = overview.topics.find(([name]) => name === form.name)?.[1].length || 0;
    const known = overview.topics.some(([name]) => name === (form.becomes || '').trim().toLowerCase());
    const box = input('becomes', 'Another topic, a new name, or nothing to drop it');
    box.setAttribute('list', 'types-topics');
    return [
      field(`"${form.name}" becomes`, box),
      make('p', 'pipe-note', `${images(count)}. ${form.becomes ? (known ? 'That topic exists, so the two become one.' : 'A new name for this topic.') : 'Left empty, these images have no topic.'}`),
      actions(button(form.becomes ? 'Save' : 'Drop the topic', 'compact', () => void changeTypes({ kind: 'topic', name: form.name, becomes: form.becomes || '' }))),
    ];
  }

  function typeRow(kind) {
    const hashes = imagesOf(kind.name);
    const row = make('div', 'types-row');
    const name = make('button', 'types-name', kind.name);
    name.type = 'button';
    name.addEventListener('click', () => void look(kind.name, hashes));
    row.append(name, make('span', 'types-count', formatCount(hashes.length)));
    const start = (label, next) => button(label, 'ghost compact', () => { form = next; draw(); });
    row.append(
      start('Rename', { kind: 'rename', key: kind.key, name: kind.name, covers: kind.covers }),
      kind.key === UNSORTED ? make('span') : start('Merge', { kind: 'merge', key: kind.key }),
      start('Split', { kind: 'add', from: [kind.key] }),
    );
    const parts = [row];
    if (form && form.kind !== 'topic' && (form.key || (!form.fresh && form.at)) === kind.key) parts.push(formBox());
    return parts;
  }

  function formBox() {
    const box = make('div', 'types-form');
    box.append(...{ rename: renameForm, merge: mergeForm, add: addForm, topic: topicForm }[form.kind]());
    return box;
  }

  function draw({ keepFocus = false } = {}) {
    if (!dialog.open) return;
    if (!overview) {
      body.replaceChildren(make('p', 'pipe-note', 'Counting…'));
      return;
    }
    const focused = keepFocus && document.activeElement?.dataset?.key;
    const caret = focused ? document.activeElement.selectionStart : 0;
    const scroll = body.scrollTop;
    // A split starts at its type's row and stays there, whatever is ticked afterwards.
    if (form?.kind === 'add' && !form.fresh && !form.at) [form.at] = form.from;
    const parts = [];
    if (busy) parts.push(make('p', 'pipe-note is-result', busy));

    const head = make('div', 'types-head');
    head.append(make('h3', null, 'Types'), button('+ New type', 'secondary compact', () => { form = { kind: 'add', fresh: true, from: [] }; draw(); }));
    parts.push(head);
    if (form?.fresh) parts.push(formBox());
    parts.push(...overview.list.flatMap(typeRow));

    parts.push(make('h3', null, `Topics (${formatCount(overview.topics.length)})`));
    const search = make('input', 'dialog-input');
    search.type = 'search';
    search.placeholder = 'Find a topic to rename, merge or drop';
    search.value = topicSearch;
    search.dataset.key = 'topic-search';
    search.addEventListener('input', () => { topicSearch = search.value; draw({ keepFocus: true }); });
    parts.push(search);
    if (form?.kind === 'topic') parts.push(formBox());
    const wanted = topicSearch.trim().toLowerCase();
    const row = make('div', 'rating-chips');
    for (const [name, hashes] of overview.topics.filter(([name]) => name.includes(wanted)).slice(0, 30)) {
      const chip = make('button', 'rating-chip');
      chip.type = 'button';
      chip.append(make('span', null, name), make('strong', null, formatCount(hashes.length)));
      chip.addEventListener('click', () => { form = { kind: 'topic', name }; draw(); });
      row.append(chip);
    }
    parts.push(row);

    if (overview.edits.length) {
      parts.push(make('h3', null, 'Changes'));
      const last = overview.edits.find(edit => !edit.undone);
      for (const edit of overview.edits) {
        const line = make('div', `types-change${edit.undone ? ' is-undone' : ''}`);
        const notes = [
          new Date(edit.at).toLocaleString([], { dateStyle: 'medium', timeStyle: 'short' }),
          edit.moved ? `${formatCount(edit.moved)} moved` : '',
          edit.asking ? `${formatCount(edit.asking)} still to sort` : '',
          edit.undone ? 'undone' : '',
        ].filter(Boolean);
        line.append(make('span', null, edit.says), make('span', 'types-count', notes.join(' · ')));
        if (edit === last) line.append(button('Undo', 'secondary compact', () => void undo()));
        parts.push(line);
      }
      if (last?.asking) parts.push(button('Sort them now', 'secondary compact', () => void sortNow()));
    }
    const topics = make('datalist');
    topics.id = 'types-topics';
    topics.append(...overview.topics.map(([name]) => new Option(name, name)));
    parts.push(topics);

    body.replaceChildren(...parts);
    body.scrollTop = scroll;
    if (busy) for (const element of body.querySelectorAll('button, input, select, textarea')) element.disabled = true;
    if (focused) {
      const again = body.querySelector(`[data-key="${focused}"]`);
      again?.focus({ preventScroll: true });
      try { again?.setSelectionRange(caret, caret); } catch { /* a search field that has no caret */ }
    }
  }

  byId('edit-types-button').addEventListener('click', () => void open());
  byId('types-close').addEventListener('click', close);

  return { ANY, has, inFinds, privateBadge, inUse, types, renderSidebar, select, setLabel, fillPickers, reload, open, close, levelName, dialog };
})();

'use strict';

const tauri = window.__TAURI__;
const invoke = tauri?.core?.invoke;
const dialog = tauri?.dialog;
const convertFileSrc = tauri?.core?.convertFileSrc;
const event = tauri?.event;
const tauriWindow = tauri?.window;
const webview = tauri?.webview;

if (!invoke || !dialog || !convertFileSrc || !event || !tauriWindow) {
  console.error('Tauri API is not available.');
}

const IMPORT_EXTENSIONS = ['jpg', 'jpeg', 'png', 'gif', 'bmp', 'webp', 'tiff', 'tif', 'heic', 'heif'];

const currentWindow = () => tauriWindow?.getCurrentWindow?.();

window.categorizerAPI = {
  showWindow: () => currentWindow()?.show?.(),

  // The window is undecorated, so the in-page title bar drives these itself. Dragging and
  // double-click-to-maximize are handled by Tauri's own drag-region script, not from here.
  minimizeWindow: () => currentWindow()?.minimize?.(),
  toggleMaximizeWindow: () => currentWindow()?.toggleMaximize?.(),
  closeWindow: () => currentWindow()?.close?.(),
  isWindowMaximized: () => currentWindow()?.isMaximized?.() ?? Promise.resolve(false),
  onWindowResized: callback => currentWindow()?.onResized?.(() => callback()),
  // Hands the press to the OS, which then runs its own resize loop — no setSize-per-mousemove, so
  // snapping and the window's minimum size keep working. Direction is a tao ResizeDirection name.
  startResizeDragging: direction => currentWindow()?.startResizeDragging?.(direction),

  // Where the window opens: a default the user stamps by hand from Settings, never tracked
  // automatically (see `save_window_defaults` in lib.rs for why).
  getWindowDefaults: () => invoke('get_window_defaults'),
  saveWindowDefaults: () => invoke('save_window_defaults'),
  clearWindowDefaults: () => invoke('clear_window_defaults'),

  getSettings: () => invoke('get_app_settings'),
  setTileSize: tileSize => invoke('set_tile_size', { tileSize }),
  setDarkMode: darkMode => invoke('set_dark_mode', { darkMode }),
  setBlurHoverReveal: reveal => invoke('set_blur_hover_reveal', { reveal }),
  setBlurNsfw: blurNsfw => invoke('set_blur_nsfw', { blurNsfw }),
  setBlurUnchecked: blur => invoke('set_blur_unchecked', { blur }),

  // Automatic daily refresh (headless, Task-Scheduler-driven)
  getAutoRefreshSettings: () => invoke('get_auto_refresh_settings'),
  setAutoRefreshSettings: settings => invoke('set_auto_refresh_settings', settings),

  // A nightly refresh runs in a SEPARATE process, so none of the progress events above reach this
  // window — that process emits them to its own (windowless) event bus. These two are the whole
  // bridge: the run publishes a small state file, and a stop is a sentinel file it polls for.
  // Returns null when nothing is running, including when a killed run left a stale file behind.
  getAutoRefreshRun: () => invoke('get_auto_refresh_run'),
  cancelAutoRefreshRun: () => invoke('cancel_auto_refresh_run'),

  // What the next scheduled run would have to process, counted off each folder's last scan rather
  // than off the disk — a scan of a large root takes minutes and this is a screen, not a job.
  getAutoRefreshQueue: () => invoke('get_auto_refresh_queue'),
  // Launches the scheduled run now, as a separate process, exactly as the nightly trigger does.
  // Resolves once it has been started, not when it finishes: watch `getAutoRefreshRun` for that.
  runAutoRefreshNow: () => invoke('run_auto_refresh_now'),

  scanLibrary: root => invoke('scan_library', { root }),
  setSourcePattern: (root, preset, regex) => invoke('set_source_pattern', { root, preset, regex }),
  addManualSourceFolder: (root, folderPath) => invoke('add_manual_source_folder', { root, folderPath }),
  removeManualSourceFolder: (root, folderName) => invoke('remove_manual_source_folder', { root, folderName }),

  // How many screenshots were TAKEN over the last N days, from screenshot-tool's own log —
  // not from this library, which only knows what survived on disk. Takes no root: it is a
  // property of the machine, not of a folder.
  getCaptureActivity: days => invoke('get_capture_activity', { days }),

  // `scope` on every analyze call below narrows a pass to one category or folder ({ category } /
  // { folder }; a category of '' means unclassified). Omitted or null = the whole library, which is
  // what the Analyze row always asks for. It never widens a pass: excluded folders and categories
  // stay excluded.

  // Text (OCR) analysis
  analyzeText: (root, force, scope = null) => invoke('analyze_text', { root, force, scope }),
  cancelTextAnalysis: () => invoke('cancel_text_analysis'),
  setTextThresholds: (root, wordThreshold, areaThreshold) =>
    invoke('set_text_thresholds', { root, wordThreshold, areaThreshold }),
  setFolderAnalysisIncluded: (root, folderName, included) =>
    invoke('set_folder_analysis_included', { root, folderName, included }),
  setCategoryAnalysisIncluded: (root, categoryName, included) =>
    invoke('set_category_analysis_included', { root, categoryName, included }),
  onTextAnalysisProgress: callback => event.listen('text-analysis-progress', message => callback(message.payload)),
  onTextAnalysisFinished: callback => event.listen('text-analysis-finished', message => callback(message.payload)),

  // OCR text extraction (saves recognized text to a sidecar folder)
  // `indexedOnly` narrows a run to the categories the text index covers. The Analyze row passes
  // false (extract everything outstanding); the Extracted Text panel passes true, so the count it
  // offered is exactly the work that runs.
  extractText: (root, force, indexedOnly = false, scope = null) =>
    invoke('extract_text', { root, force, indexedOnly, scope }),
  cancelTextExtraction: () => invoke('cancel_text_extraction'),
  onTextExtractionProgress: callback => event.listen('text-extraction-progress', message => callback(message.payload)),
  onTextExtractionFinished: callback => event.listen('text-extraction-finished', message => callback(message.payload)),

  // Extracted-text search. The same index `icat` reads from a terminal — the panel is one of two
  // front ends, not the source of truth. `getTextStatus` deliberately never builds: opening the
  // panel must not start work.
  getTextStatus: root => invoke('get_text_status', { root }),
  buildTextIndex: root => invoke('build_text_index', { root }),
  searchText: (root, args, snippetWidth = 300) => invoke('search_text', { root, args, snippetWidth }),
  getTextTimeline: (root, args, bucketHours) => invoke('get_text_timeline', { root, args, bucketHours }),
  getImageText: (root, hash) => invoke('get_image_text', { root, hash }),
  categorizeImages: (root, hashes, category) => invoke('categorize_images', { root, hashes, category }),
  setTextIndexFolderIncluded: (root, folderName, included) =>
    invoke('set_text_index_folder_included', { root, folderName, included }),

  // Topic layer: one local-LLM call per time bucket, never per image. Nothing here runs by itself.
  getTopicStatus: (root, bucketHours) => invoke('get_topic_status', { root, bucketHours }),
  generateTopics: (root, bucketHours, force) => invoke('generate_topics', { root, bucketHours, force }),
  cancelTopics: () => invoke('cancel_topics'),
  onTopicsProgress: callback => event.listen('topics-progress', message => callback(message.payload)),
  onTopicsFinished: callback => event.listen('topics-finished', message => callback(message.payload)),

  // NSFW (explicit content) analysis
  analyzeNsfw: (root, force, scope = null) => invoke('analyze_nsfw', { root, force, scope }),
  cancelNsfwAnalysis: () => invoke('cancel_nsfw_analysis'),
  setNsfwThreshold: (root, threshold) => invoke('set_nsfw_threshold', { root, threshold }),
  setSuggestiveThreshold: (root, threshold) => invoke('set_suggestive_threshold', { root, threshold }),
  getNsfwModelInfo: () => invoke('get_nsfw_model_info'),
  downloadNsfwModel: () => invoke('download_nsfw_model'),
  onNsfwAnalysisProgress: callback => event.listen('nsfw-analysis-progress', message => callback(message.payload)),
  onNsfwAnalysisFinished: callback => event.listen('nsfw-analysis-finished', message => callback(message.payload)),

  // Video de-duplication: OCR the title bar, group frames by video, sample N. Produces a standalone
  // chunk plan file the vision pass then reads.
  buildChunkPlan: (root, force, scope = null) => invoke('build_chunk_plan', { root, force, scope }),
  cancelChunkScan: () => invoke('cancel_chunk_scan'),
  getChunkPlan: root => invoke('get_chunk_plan', { root }),
  regenerateChunkPlan: root => invoke('regenerate_chunk_plan', { root }),
  discardChunkPlan: root => invoke('discard_chunk_plan', { root }),
  onChunkScanProgress: callback => event.listen('chunk-scan-progress', message => callback(message.payload)),
  onChunkScanFinished: callback => event.listen('chunk-scan-finished', message => callback(message.payload)),

  // Vision descriptions (images → words) via a local OpenAI-compatible model.
  analyzeVision: (root, force, scope = null) => invoke('analyze_vision', { root, force, scope }),
  cancelVisionAnalysis: () => invoke('cancel_vision_analysis'),
  getVisionSettings: () => invoke('get_vision_settings'),
  setVisionSettings: (endpoint, model, apiKey, idleUnload, idleMinutes) =>
    invoke('set_vision_settings', { endpoint, model, apiKey, idleUnload, idleMinutes }),
  listVisionModels: () => invoke('list_vision_models'),
  loadVisionModel: model => invoke('load_vision_model', { model }),
  onVisionAnalysisProgress: callback => event.listen('vision-analysis-progress', message => callback(message.payload)),
  onVisionAnalysisFinished: callback => event.listen('vision-analysis-finished', message => callback(message.payload)),

  // Idle lease over the local model: the app lets a model IT loaded unload after a quiet spell.
  // `noteAppActivity` is the "someone is still working in here" heartbeat that holds it open.
  getVisionIdleStatus: () => invoke('get_vision_idle_status'),
  noteAppActivity: () => invoke('note_app_activity'),
  onModelLeaseReleased: callback => event.listen('model-lease-released', message => callback(message.payload)),

  // Geo layer: countries derived from the vision descriptions, plus country sets built from them.
  // Purely additive — these read/write their own sidecars and never touch image categories.
  deriveGeo: root => invoke('derive_geo', { root }),
  // Scene-kind pass: text-only over the descriptions, so country sets can drop interiors,
  // talking heads and screenshots that carry a real country but show no place.
  classifyKinds: (root, force) => invoke('classify_kinds', { root, force }),
  cancelKindClassification: () => invoke('cancel_kind_classification'),
  getKindSummary: root => invoke('get_kind_summary', { root }),
  // Re-runs only the inheritance step (which unlooked-at frames may take their video's kind) from
  // the labels already on disk. No model, instant — the way a changed propagation rule reaches a
  // library without re-classifying it.
  repropagateKinds: root => invoke('repropagate_kinds', { root }),
  onKindProgress: callback => event.listen('kind-classification-progress', message => callback(message.payload)),
  onKindFinished: callback => event.listen('kind-classification-finished', message => callback(message.payload)),
  getGeoSummary: root => invoke('get_geo_summary', { root }),
  getGeoCoverage: root => invoke('get_geo_coverage', { root }),
  buildGeoSets: (root, targetSize) => invoke('build_geo_sets', { root, targetSize }),
  getGeoSets: root => invoke('get_geo_sets', { root }),
  // Whether what the panel is showing has been overtaken by something written since — including by
  // super-image-viewer, which writes the exclusion list. Cheap (never parses the records file), so
  // it can be re-checked whenever the window comes back rather than only on a full reload.
  getGeoStatus: root => invoke('get_geo_status', { root }),
  getGeoSetImages: (root, setId) => invoke('get_geo_set_images', { root, setId }),
  openGeoGazetteer: root => invoke('open_geo_gazetteer', { root }),
  // The worklist's decision table. `setGeoOverride` writes the gazetteer and nothing else — the
  // decision reaches the records on the next derive, which the worklist says out loud.
  // action: 'place' (with a country, or "A, B" for a route) | 'reject' | 'clear'.
  getGeoOverrides: root => invoke('get_geo_overrides', { root }),
  // The frames a worklist string actually came from, for deciding it by eye. Returns hashes +
  // descriptions; the caller resolves the hashes against the library it already holds.
  getGeoLocationImages: (root, location, limit) =>
    invoke('get_geo_location_images', { root, location, limit }),
  setGeoOverride: (root, location, action, country) =>
    invoke('set_geo_override', { root, location, action, country: country ?? null }),
  // Post-build review: what is wrong with the sets that already exist, and the fixes for it.
  // `applyGeoReview` only writes the exclusion list and the gazetteer — re-deriving and rebuilding
  // stay separate calls so the user sees them happen.
  reviewGeoSets: root => invoke('review_geo_sets', { root }),
  applyGeoReview: (root, fixes) => invoke('apply_geo_review', { root, fixes }),

  // Analysis panel. Counted off the sidecar, never the disk, so it answers at once. `preview`
  // re-applies the classification rules in memory; `apply` saves the result (what a scan ends with).
  getPipelineOverview: (root, scope = null) => invoke('get_pipeline_overview', { root, scope }),
  previewRules: root => invoke('preview_rules', { root }),
  applyRulesNow: root => invoke('apply_rules_now', { root }),
  getRatingOverview: root => invoke('get_rating_overview', { root }),
  getHistoryOverview: root => invoke('get_history_overview', { root }),
  // The whole description, text and labels of one image; the library view only has their lengths.
  getImageDetails: (root, hash) => invoke('get_image_details', { root, hash }),
  getCardTexts: (root, hashes) => invoke('get_card_texts', { root, hashes }),
  getImageHistory: (root, hash) => invoke('get_image_history', { root, hash }),
  goBack: (root, at, { allowMilder = false, apply = false } = {}) => invoke('go_back', { root, at, allowMilder, apply }),
  returnToNewestLabels: root => invoke('return_to_newest_labels', { root }),
  acceptLowerLevels: root => invoke('accept_lower_levels', { root }),
  getSortingOverview: root => invoke('get_sorting_overview', { root }),
  useSorting: root => invoke('use_sorting', { root }),
  getSortedTitles: (root, hashes) => invoke('get_sorted_titles', { root, hashes }),
  getLabels: root => invoke('get_labels', { root }),
  setLabel: (root, hashes, field, value) => invoke('set_label', { root, hashes, field, value }),
  editTypes: (root, edit) => invoke('edit_types', { root, edit }),
  undoTypeEdit: root => invoke('undo_type_edit', { root }),
  tryType: (root, { name, covers, topic, from }) => invoke('try_type', { root, name, covers, topic, from }),
  sortWaiting: root => invoke('sort_waiting', { root }),
  setRatingsInUse: (root, inUse) => invoke('set_ratings_in_use', { root, inUse }),
  refreshSearchIndex: root => invoke('refresh_search_index', { root }),
  searchImages: (root, query) => invoke('search_images', { root, query }),
  onSearchIndexProgress: callback => event.listen('search-index-progress', message => callback(message.payload)),
  askAgainUnanswered: root => invoke('ask_again_unanswered', { root }),

  // The K-pop category's accounting and its learned titles. Adding or removing one puts it into
  // effect immediately (the rules are re-applied and saved) and returns the fresh overview.
  getKpopOverview: root => invoke('get_kpop_overview', { root }),
  addKpopTitle: (root, text) => invoke('add_kpop_title', { root, text }),
  removeKpopTitle: (root, key) => invoke('remove_kpop_title', { root, key }),
  openKpopTermsFile: root => invoke('open_kpop_terms_file', { root }),

  // Category management
  createCategory: (root, name) => invoke('create_category', { root, name }),
  renameCategory: (root, oldName, newName) => invoke('rename_category', { root, oldName, newName }),
  deleteCategory: (root, name) => invoke('delete_category', { root, name }),

  assignCategory: (root, hash, category) => invoke('assign_category', { root, hash, category }),
  // relativePath says which FILE to move: duplicates share one hash, so the hash alone is ambiguous.
  moveImage: (root, hash, relativePath, targetFolder) =>
    invoke('move_image', { root, hash, relativePath, targetFolder }),

  // Manual import: copy images (or whole folders of them) from anywhere into a library subfolder.
  importImages: (root, targetFolder, paths) => invoke('import_images', { root, targetFolder, paths }),

  chooseImagesToImport: async () => {
    const selection = await dialog.open({
      title: 'Choose Images to Import',
      multiple: true,
      filters: [{ name: 'Images', extensions: IMPORT_EXTENSIONS }],
    });
    if (!selection) return null;
    return Array.isArray(selection) ? selection : [selection];
  },

  chooseFolderToImport: async () => {
    const folderPath = await dialog.open({
      title: 'Choose a Folder of Images to Import',
      directory: true,
      multiple: false,
    });
    if (!folderPath) return null;
    return [folderPath];
  },

  // Fires while files are dragged over the window and when they land. `dragDropEnabled` defaults to
  // true on the Tauri window, which suppresses the webview's own HTML5 drop events — so this is the
  // only way to see an OS drag, and it's also the only way to learn the real on-disk paths.
  // Tauri emits 'enter' | 'over' | 'drop' | 'leave'. 'enter' fires first and must show the overlay
  // too — treating it as a cancel made the overlay blink off before the first 'over' restored it.
  onFileDrop: callback =>
    webview?.getCurrentWebview?.()?.onDragDrop?.(dropEvent => {
      const { type, paths } = dropEvent.payload;
      if (type === 'enter' || type === 'over') callback({ state: 'over' });
      else if (type === 'drop') callback({ state: 'drop', paths: paths || [] });
      else callback({ state: 'cancel' });
    }),

  openImage: filePath => invoke('open_image', { filePath }),
  revealImage: filePath => invoke('reveal_image', { filePath }),
  openRootFolder: root => invoke('open_root_folder', { root }),

  floatImage: request => invoke('float_image', { request }),
  getFileUrl: filePath => convertFileSrc(filePath),

  chooseRootFolder: async currentPath => {
    const folderPath = await dialog.open({
      title: 'Choose Image Library Root Folder',
      defaultPath: currentPath || undefined,
      directory: true,
      multiple: false,
    });
    if (!folderPath) return null;
    return invoke('choose_root_folder', { folderPath });
  },

  selectRootFolder: rootPath => invoke('select_root_folder', { root: rootPath }),

  chooseManualSourceFolder: async root => {
    const folderPath = await dialog.open({
      title: 'Choose a Source Subfolder',
      defaultPath: root || undefined,
      directory: true,
      multiple: false,
    });
    if (!folderPath) return null;
    return invoke('add_manual_source_folder', { root, folderPath });
  },
};

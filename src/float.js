// One floating image (`float_window.rs` opens it). Drag to move, wheel or corner to resize, double-click or
// Esc to close.
const { invoke, convertFileSrc } = window.__TAURI__.core;
const thisWindow = window.__TAURI__.window.getCurrentWindow();
const shown = window.__FLOAT__ || {};
const image = document.getElementById('image');
const grip = document.getElementById('grip');

image.addEventListener('error', () => {
  // Once: a fallback that fails too would otherwise be asked for again forever.
  if (shown.fallback) image.src = convertFileSrc(shown.fallback);
  shown.fallback = null;
});
image.title = shown.name || '';
image.src = convertFileSrc(shown.path || '');

// One resize at a time, always to the newest size: a wheel sends far more steps than a window can take.
let wanted = null;
let resizing = false;
async function resizeTo(width, anchor) {
  wanted = { width, anchor };
  if (resizing) return;
  resizing = true;
  while (wanted) {
    const next = wanted;
    wanted = null;
    const shape = image.naturalWidth ? image.naturalHeight / image.naturalWidth : innerHeight / innerWidth;
    const physical = next.width * devicePixelRatio;
    await invoke('resize_float', { width: physical, height: physical * shape, anchor: next.anchor }).catch(() => {});
  }
  resizing = false;
}

window.addEventListener('wheel', event => {
  event.preventDefault();
  const from = wanted?.width ?? innerWidth;
  void resizeTo(from * Math.exp(-event.deltaY * 0.0012), [event.clientX / innerWidth, event.clientY / innerHeight]);
}, { passive: false });

grip.addEventListener('pointerdown', event => {
  event.stopPropagation();
  grip.setPointerCapture(event.pointerId);
});
grip.addEventListener('pointermove', event => {
  if (grip.hasPointerCapture(event.pointerId)) void resizeTo(Math.max(48, event.clientX), [0, 0]);
});

// The window move starts only once the pointer has moved, so a plain click stays a click.
let pressed = null;
// Clicks in a row, without a drag among them.
let clicks = 0;
document.addEventListener('pointerdown', event => {
  pressed = event.button === 0 && event.target === image ? { x: event.clientX, y: event.clientY } : null;
});
document.addEventListener('pointermove', event => {
  if (!pressed || Math.hypot(event.clientX - pressed.x, event.clientY - pressed.y) < 4) return;
  pressed = null;
  clicks = 0;
  void thisWindow.startDragging();
});
document.addEventListener('pointerup', () => { pressed = null; });

image.addEventListener('click', () => { clicks += 1; });
image.addEventListener('dblclick', () => { if (clicks >= 2) void thisWindow.close(); });
document.getElementById('close').addEventListener('click', () => void thisWindow.close());
document.addEventListener('keydown', event => {
  if (event.key === 'Escape') void thisWindow.close();
});
document.addEventListener('contextmenu', event => event.preventDefault());

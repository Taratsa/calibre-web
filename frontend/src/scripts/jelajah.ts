/**
 * Jelajah: a pannable wall of cover thumbnails drawn on one canvas.
 * Behaviour follows the reference wall: three depth layers that move at different speeds, drag with inertia,
 * pinch or wheel zoom around the pointer, and a click that opens a card. No camera, no hand tracking.
 */

interface Tile {
  id: number;
  t: string;
  a: string;
  y: string;
  p: string;
  tags: string[];
  f: string[];
  u: string;
  c: string;
}

const LAYER_K = [0.6, 0.8, 1.0];
const SPACING = 260;
const ZOOM_MIN = 0.5;
const ZOOM_MAX = 2.4;
const TILE_W = 120;
const TILE_H = 180;
const CLICK_SLOP = 6;
const HOLD_MS = 600;
const IDLE_DELAY_MS = 1800;

const data = JSON.parse(document.getElementById('jelajah-data')?.textContent ?? '[]') as Tile[];
const wall = document.getElementById('jelajah-wall');
const canvas = document.getElementById('jelajah-canvas') as HTMLCanvasElement | null;
const card = document.getElementById('jelajah-card');
const cardBody = document.getElementById('jelajah-card-body');
const closeBtn = document.getElementById('jelajah-close');

if (wall && canvas && card && cardBody && closeBtn && data.length) {
  const ctx = canvas.getContext('2d');
  if (ctx) start(ctx, canvas, data, card, cardBody, closeBtn);
}

function start(
  ctx: CanvasRenderingContext2D,
  canvas: HTMLCanvasElement,
  tiles: Tile[],
  card: HTMLElement,
  cardBody: HTMLElement,
  closeBtn: HTMLElement,
) {
  // Randomise placement on every load: shuffle the books, deal them to layers, then give each layer's
  // books a random cell on its grid with a small random offset inside the cell.
  const order = shuffle(tiles.slice());
  const per = Math.ceil(order.length / LAYER_K.length);
  const layers = LAYER_K.map((k, li) => {
    const items = order.slice(li * per, (li + 1) * per);
    const n = Math.max(2, Math.ceil(Math.sqrt(items.length * 1.3)));
    const cells = shuffle([...Array(n * n).keys()]);
    const placed = items.map((tile, idx) => {
      const cell = cells[idx];
      const jx = (Math.random() - 0.5) * 0.6;
      const jy = (Math.random() - 0.5) * 0.6;
      return {
        tile,
        px: ((cell % n) + 0.5 + jx) * SPACING,
        py: (Math.floor(cell / n) + 0.5 + jy) * SPACING,
      };
    });
    return { k, n, size: n * SPACING, items: placed };
  });

  // Tile images: one <img> per tile; drawn to the canvas once loaded.
  const images = new Map<number, HTMLImageElement>();
  for (const t of tiles) {
    const img = new Image();
    img.decoding = 'async';
    img.src = `${t.c}/md`;
    images.set(t.id, img);
  }

  const cam = { x: 0, y: 0, z: 1, zt: 1, vx: 0, vy: 0 };
  let W = 0;
  let H = 0;
  let dpr = 1;
  let openTile: Tile | null = null;
  let lastInputAt = performance.now();
  let idleBlend = 0;
  let idleX = 0;
  let idleY = 0;
  const reduceMotion = window.matchMedia('(prefers-reduced-motion: reduce)');
  let drag: { x0: number; y0: number; x: number; y: number; t: number; t0: number; moved: boolean; vx: number; vy: number } | null = null;
  const pointers = new Map<number, { x: number; y: number }>();
  let pinch: { d0: number; z0: number; mx: number; my: number } | null = null;

  function resize() {
    const rect = canvas.getBoundingClientRect();
    W = rect.width;
    H = rect.height;
    dpr = Math.min(window.devicePixelRatio || 1, 2);
    canvas.width = Math.round(W * dpr);
    canvas.height = Math.round(H * dpr);
  }
  window.addEventListener('resize', resize);
  resize();

  // Start centred on the middle of the grid, so the first screen is full of covers.
  cam.x = layers[layers.length - 1].size / 2;
  cam.y = layers[layers.length - 1].size / 2;

  function tileRects(): Array<{ tile: Tile; x: number; y: number; w: number; h: number }> {
    const out: Array<{ tile: Tile; x: number; y: number; w: number; h: number }> = [];
    const cx = W / 2;
    const cy = H / 2;
    for (const L of layers) {
      const kz = L.k * cam.z;
      const hw = cx / kz + TILE_W;
      const hh = cy / kz + TILE_H;
      L.items.forEach(({ tile, px, py }) => {
        const dx0 = px - cam.x - idleX;
        const dy0 = py - cam.y - idleY;
        const i0 = Math.ceil((-hw - dx0) / L.size);
        const i1 = Math.floor((hw - dx0) / L.size);
        const j0 = Math.ceil((-hh - dy0) / L.size);
        const j1 = Math.floor((hh - dy0) / L.size);
        for (let i = i0; i <= i1; i++) {
          for (let j = j0; j <= j1; j++) {
            const x = cx + kz * (dx0 + i * L.size);
            const y = cy + kz * (dy0 + j * L.size);
            const w = TILE_W * kz;
            const h = TILE_H * kz;
            if (x + w < 0 || x - w > W || y + h < 0 || y - h > H) continue;
            out.push({ tile, x, y, w, h });
          }
        }
      });
    }
    return out;
  }

  function hit(x: number, y: number) {
    const rects = tileRects();
    for (let n = rects.length - 1; n >= 0; n--) {
      const r = rects[n];
      if (Math.abs(x - r.x) <= r.w / 2 && Math.abs(y - r.y) <= r.h / 2) return r.tile;
    }
    return null;
  }

  function draw() {
    ctx.setTransform(1, 0, 0, 1, 0, 0);
    ctx.fillStyle = '#fff';
    ctx.fillRect(0, 0, canvas.width, canvas.height);
    ctx.imageSmoothingQuality = 'high';
    for (const r of tileRects()) {
      const img = images.get(r.tile.id);
      if (!img || !img.complete || !img.naturalWidth) continue;
      ctx.save();
      ctx.shadowColor = 'rgba(30,24,16,0.2)';
      ctx.shadowBlur = 8 * dpr;
      ctx.shadowOffsetY = 3 * dpr;
      ctx.drawImage(img, (r.x - r.w / 2) * dpr, (r.y - r.h / 2) * dpr, r.w * dpr, r.h * dpr);
      ctx.restore();
    }
  }

  let last = performance.now();
  function frame(now: number) {
    const dt = Math.min(0.05, (now - last) / 1000);
    last = now;
    const idleTarget = !reduceMotion.matches && now - lastInputAt >= IDLE_DELAY_MS ? 1 : 0;
    idleBlend += (idleTarget - idleBlend) * (1 - Math.exp(-dt * 0.7));
    idleX = Math.sin(now * 0.00013) * 34 * idleBlend;
    idleY = Math.sin(now * 0.0001 + 1.3) * 22 * idleBlend;
    if (!(drag && drag.moved)) {
      cam.x += (cam.vx / cam.z) * dt;
      cam.y += (cam.vy / cam.z) * dt;
      const decay = Math.exp(-dt * 4);
      cam.vx *= decay;
      cam.vy *= decay;
    }
    cam.z += (cam.zt - cam.z) * (1 - Math.exp(-dt * 7));
    draw();
    requestAnimationFrame(frame);
  }
  requestAnimationFrame(frame);

  canvas.addEventListener('pointerdown', (e) => {
    lastInputAt = performance.now();
    canvas.setPointerCapture(e.pointerId);
    pointers.set(e.pointerId, { x: e.clientX, y: e.clientY });
    if (pointers.size === 2) {
      const [a, b] = [...pointers.values()];
      pinch = { d0: Math.hypot(a.x - b.x, a.y - b.y) || 1, z0: cam.zt, mx: (a.x + b.x) / 2, my: (a.y + b.y) / 2 };
      drag = null;
      return;
    }
    drag = { x0: e.clientX, y0: e.clientY, x: e.clientX, y: e.clientY, t: performance.now(), t0: performance.now(), moved: false, vx: 0, vy: 0 };
  });

  canvas.addEventListener('pointermove', (e) => {
    if (pointers.has(e.pointerId)) pointers.set(e.pointerId, { x: e.clientX, y: e.clientY });
    if (pinch && pointers.size >= 2) {
      lastInputAt = performance.now();
      const [a, b] = [...pointers.values()];
      const d = Math.hypot(a.x - b.x, a.y - b.y) || 1;
      const mx = (a.x + b.x) / 2;
      const my = (a.y + b.y) / 2;
      cam.zt = clamp(pinch.z0 * (d / pinch.d0), ZOOM_MIN, ZOOM_MAX);
      cam.x -= (mx - pinch.mx) / cam.z;
      cam.y -= (my - pinch.my) / cam.z;
      pinch.mx = mx;
      pinch.my = my;
      return;
    }
    if (!drag) return;
    const now = performance.now();
    const dx = e.clientX - drag.x;
    const dy = e.clientY - drag.y;
    const dts = Math.max(1, now - drag.t) / 1000;
    if (!drag.moved && Math.hypot(e.clientX - drag.x0, e.clientY - drag.y0) > CLICK_SLOP) {
      drag.moved = true;
      canvas.classList.add('dragging');
    }
    if (drag.moved) {
      lastInputAt = now;
      cam.x -= dx / cam.z;
      cam.y -= dy / cam.z;
      drag.vx = drag.vx * 0.5 + (-dx / dts) * 0.5;
      drag.vy = drag.vy * 0.5 + (-dy / dts) * 0.5;
    }
    drag.x = e.clientX;
    drag.y = e.clientY;
    drag.t = now;
  });

  function release(e: PointerEvent) {
    pointers.delete(e.pointerId);
    if (pinch) {
      if (pointers.size < 2) pinch = null;
      drag = null;
      return;
    }
    if (drag && drag.moved) {
      const stale = performance.now() - drag.t > 80;
      const cap = W * 3;
      cam.vx = stale ? 0 : clamp(drag.vx, -cap, cap);
      cam.vy = stale ? 0 : clamp(drag.vy, -cap, cap);
    }
    if (drag && !drag.moved && performance.now() - drag.t0 < HOLD_MS * 2) {
      const tile = hit(drag.x0 - canvas.getBoundingClientRect().left, drag.y0 - canvas.getBoundingClientRect().top);
      if (tile) openCard(tile);
    }
    drag = null;
    canvas.classList.remove('dragging');
  }
  canvas.addEventListener('pointerup', release);
  canvas.addEventListener('pointercancel', release);

  const stage = card.parentElement;
  stage?.addEventListener(
    'wheel',
    (e) => {
      const overCard = card.contains(e.target as Node);
      const cardCanScroll = card.scrollHeight > card.clientHeight &&
        ((e.deltaY < 0 && card.scrollTop > 0) ||
          (e.deltaY > 0 && card.scrollTop + card.clientHeight < card.scrollHeight));
      if (overCard && cardCanScroll) return;
      e.preventDefault();
      lastInputAt = performance.now();
      const f = e.ctrlKey ? 0.012 : 0.0016;
      const oldZoom = cam.zt;
      const nextZoom = clamp(oldZoom * Math.exp(-e.deltaY * f), ZOOM_MIN, ZOOM_MAX);
      const rect = canvas.getBoundingClientRect();
      const anchorX = e.clientX - rect.left - W / 2;
      const anchorY = e.clientY - rect.top - H / 2;
      cam.x += anchorX * (1 / oldZoom - 1 / nextZoom);
      cam.y += anchorY * (1 / oldZoom - 1 / nextZoom);
      cam.zt = nextZoom;
    },
    { passive: false },
  );

  function openCard(tile: Tile) {
    openTile = tile;
    cardBody.textContent = '';
    const h = document.createElement('h2');
    h.textContent = tile.t;
    cardBody.append(h);
    const meta = [tile.y, tile.a].filter(Boolean).join(' · ');
    if (meta) {
      const p = document.createElement('p');
      p.textContent = meta;
      cardBody.append(p);
    }
    if (tile.p) {
      const p = document.createElement('p');
      p.textContent = tile.p;
      cardBody.append(p);
    }
    if (tile.tags.length) {
      const p = document.createElement('p');
      p.textContent = tile.tags.join(', ');
      cardBody.append(p);
    }
    const a = document.createElement('a');
    a.href = tile.u;
    a.textContent = 'Buka halaman buku →';
    cardBody.append(a);
    card.hidden = false;
    closeBtn.focus();
  }

  function closeCard() {
    openTile = null;
    card.hidden = true;
  }
  closeBtn.addEventListener('click', closeCard);
  window.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && openTile) closeCard();
  });
}

function clamp(v: number, a: number, b: number) {
  return v < a ? a : v > b ? b : v;
}

function shuffle<T>(arr: T[]): T[] {
  for (let i = arr.length - 1; i > 0; i--) {
    const j = Math.floor(Math.random() * (i + 1));
    [arr[i], arr[j]] = [arr[j], arr[i]];
  }
  return arr;
}

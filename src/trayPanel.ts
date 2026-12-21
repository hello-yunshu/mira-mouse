// SPDX-License-Identifier: AGPL-3.0-or-later
import { invoke } from '@tauri-apps/api/core';
import './trayPanel.css';

interface TrayData {
  name: string;
  lang: string;
  subtitle: string;
  dark: boolean;
  icon?: number[];
  remote?: boolean;
  open: string;
  batteries: {
    label: string;
    text: string;
    level: number;
    charging: boolean;
    color: number[];
  }[];
  dpi?: number;
  hz?: number;
}

const panel = document.querySelector('main')!;
const icon = document.querySelector('img')!;
const cards = document.querySelector('section')!;
const metrics = document.querySelector('footer')!;
const action = (name: string) => invoke('tray_panel_action', { action: name });
const reduced = () => matchMedia('(prefers-reduced-motion: reduce)').matches;

const title = document.querySelector('strong')!;
const nameLabel = title.querySelector('span')!;
let slide: Animation | undefined;

function stopSlide() {
  slide?.cancel();
  slide = undefined;
  title.classList.remove('scrolling');
}

function startSlide() {
  stopSlide();
  const distance = title.scrollWidth - title.clientWidth;
  if (distance <= 0) return;
  if (reduced()) {
    title.title = nameLabel.textContent ?? '';
    return;
  }
  title.removeAttribute('title');
  title.classList.add('scrolling');
  const duration = Math.max(450, (distance / 32) * 1000) + 650;
  const end = 'translateX(-' + distance + 'px)';
  slide = nameLabel.animate(
    [
      { transform: 'none' },
      { transform: 'none', offset: 325 / duration },
      { transform: end, offset: 1 - 325 / duration },
      { transform: end },
    ],
    { duration, direction: 'alternate', iterations: Infinity },
  );
}

title.addEventListener('mouseenter', startSlide);
title.addEventListener('mouseleave', stopSlide);

function setIcon(png?: number[]) {
  icon.src = png
    ? 'data:image/png;base64,' + btoa(String.fromCharCode(...png))
    : '/app-icon.png';
}

function render(data: TrayData, opening: boolean) {
  panel.classList.toggle('remote-glass', !!data.remote);
  document.documentElement.lang = data.lang;
  document.documentElement.classList.toggle('dark', data.dark);
  if (opening || nameLabel.textContent !== data.name) {
    stopSlide();
    title.removeAttribute('title');
    nameLabel.textContent = data.name;
    if (!opening && title.matches(':hover')) startSlide();
  }
  document.querySelector('small')!.textContent = data.subtitle;
  document.querySelector('#open')!.setAttribute('aria-label', data.open);
  setIcon(data.icon);

  const focused = document.activeElement?.id;
  cards.replaceChildren(
    ...data.batteries.map((b, i) => {
      const card = document.createElement('button');
      card.dataset.action = 'battery';
      card.id = 'battery-' + i;
      card.setAttribute('aria-label', b.text);
      card.style.setProperty('--rgb', b.color.join(' '));
      const label = document.createElement('span');
      label.textContent = b.label;
      const value = document.createElement('b');
      value.textContent = String(b.level);
      const suffix = document.createElement('span');
      suffix.textContent = b.charging ? '% ϟ' : '%';
      value.append(suffix);
      const gauge = document.createElement('i');
      gauge.style.setProperty('--level', b.level + '%');
      card.append(label, value, gauge);
      return card;
    }),
  );
  metrics.replaceChildren();
  for (const [id, number, unit, symbol] of [
    ['dpi', data.dpi, 'DPI', '◎'],
    ['polling-rate', data.hz, 'Hz', '∿'],
  ] as const) {
    if (!number) continue;
    const button = document.createElement('button');
    button.id = id;
    button.dataset.action = id;
    const glyph = document.createElement('span');
    glyph.setAttribute('aria-hidden', 'true');
    glyph.textContent = symbol;
    button.append(glyph, number + ' ' + unit);
    metrics.append(button);
  }
  if (!opening && focused)
    document.getElementById(focused)?.focus({ preventScroll: true });
  if (opening) {
    panel.getAnimations({ subtree: true }).forEach((a) => a.cancel());
    panel.style.opacity = '1';
    cards.scrollTop = 0;
  }
}

function closePanel() {
  stopSlide();
  panel.style.opacity = '0';
}
panel.addEventListener('click', (event) => {
  const name = (event.target as Element).closest('button')?.dataset.action;
  if (name) void action(name);
});
document.addEventListener('keydown', (event) => {
  if (event.key === 'Escape') void action('close');
});
document.addEventListener('contextmenu', (e) => e.preventDefault());
Object.assign(window, {
  miraPanel: { render, close: closePanel, setIcon },
});
void action('ready');

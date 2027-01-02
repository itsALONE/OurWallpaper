'use strict';

// The HTML is the offline copy of the latest verified GitHub release (v1.3.0);
// `updateRelease()` automatically upgrades the live page to v1.3.1+ once tagged and published.
const byId = id => document.getElementById(id);
const repo = 'itsALONE/OurWallpaper';
const pinned = {
  tag: 'v1.3.0', bytes: 18565120, zipBytes: 7719468,
  hash: '2a437680de44d3af313e394ae7e741ece4a61aa0e1b573b9fb20ef8883b2ae3d'
};

function bindRelease({ tag, bytes, zipBytes, hash }) {
  const root = `https://github.com/${repo}/releases`;
  const download = `${root}/download/${tag}/`;
  const size = n => (n / 1e6).toFixed(2) + ' MB';
  const zipName = `OurWallpaper-${tag}-win-x64.zip`;
  byId('release').href = `${root}/tag/${tag}`;
  byId('download').href = download + 'ourwallpaper.exe';
  byId('download').title = `ourwallpaper.exe · ${bytes.toLocaleString('en-US')} bytes`;
  byId('zip').href = download + zipName;
  byId('zip').title = `${zipName} · ${size(zipBytes)} (${zipBytes.toLocaleString('en-US')} bytes)`;
  byId('sums').href = download + 'SHA256SUMS.txt';
  document.querySelectorAll('[data-tag]').forEach(el => el.textContent = tag);
  document.querySelectorAll('[data-size]').forEach(el => el.textContent = size(bytes));
  byId('bytes').textContent = bytes.toLocaleString('en-US');
  byId('hash').textContent = hash;
  byId('attest').textContent = `gh attestation verify .\\ourwallpaper.exe --repo ${repo} --source-ref refs/tags/${tag}`;
}

async function updateRelease() {
  if (!navigator.onLine) return;
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), 6000);
  try {
    const res = await fetch(`https://api.github.com/repos/${repo}/releases/latest`, {
      signal: controller.signal, credentials: 'omit', referrerPolicy: 'no-referrer'
    });
    if (!res.ok) return;
    const { tag_name: tag, draft, prerelease, assets } = await res.json();
    if (draft || prerelease || !/^v\d{1,6}\.\d{1,6}\.\d{1,6}$/.test(tag) || !Array.isArray(assets)) return;
    const url = `https://github.com/${repo}/releases/download/${tag}/`;
    const asset = name => assets.find(a => a.name === name && a.browser_download_url === url + name &&
      Number.isSafeInteger(a.size) && a.size > 0 && a.state === 'uploaded');
    const exe = asset('ourwallpaper.exe');
    const zip = asset(`OurWallpaper-${tag}-win-x64.zip`);
    if (!exe || !zip || !asset('SHA256SUMS.txt')) return;
    const hash = /^sha256:([\da-f]{64})$/i.exec(exe.digest)?.[1].toLowerCase();
    if (!hash || (tag === pinned.tag && hash !== pinned.hash)) return;
    bindRelease({ tag, bytes: exe.size, zipBytes: zip.size, hash });
  } catch {
    // A local file, a rate limit or a lost connection must leave a complete release available.
  } finally {
    clearTimeout(timeout);
  }
}
bindRelease(pinned);
updateRelease();

const tabs = Array.from(document.querySelectorAll('[role="tab"]'));
const frame = document.querySelector('.frame');
function selectTab(selected) {
  for (const tab of tabs) {
    const active = tab === selected;
    tab.setAttribute('aria-selected', String(active));
    tab.tabIndex = active ? 0 : -1;
    byId(tab.getAttribute('aria-controls')).hidden = !active;
  }
}
tabs.forEach((tab, i) => {
  tab.addEventListener('click', () => selectTab(tab));
  tab.addEventListener('keydown', event => {
    const next = { ArrowLeft: (i + tabs.length - 1) % tabs.length, ArrowRight: (i + 1) % tabs.length,
      Home: 0, End: tabs.length - 1 }[event.key];
    if (next === undefined) return;
    event.preventDefault();
    selectTab(tabs[next]);
    tabs[next].focus();
  });
});

const zoom = document.querySelector('dialog');
frame.addEventListener('click', () => {
  const image = frame.querySelector('[role="tabpanel"]:not([hidden]) img');
  zoom.querySelector('div').replaceChildren(image.cloneNode());
  zoom.showModal();
});
zoom.addEventListener('click', e => {
  if (e.target === zoom || e.target.closest('button')) zoom.close();
});

const menu = document.querySelector('.menu');
function setMenu(open) {
  menu.setAttribute('aria-expanded', String(open));
  byId('nav').classList.toggle('open', open);
}
menu.onclick = () => setMenu(menu.getAttribute('aria-expanded') !== 'true');
document.addEventListener('click', e => { if (!menu.contains(e.target)) setMenu(false); });
document.addEventListener('keydown', e => {
  if (e.key === 'Escape' && byId('nav').classList.contains('open')) {
    setMenu(false);
    menu.focus();
  }
});

async function copyCommand(code) {
  try {
    await navigator.clipboard.writeText(code.textContent);
    return true;
  } catch {
    // Some file:// browsers permit copying the current selection only.
    const range = document.createRange();
    range.selectNodeContents(code);
    const selection = window.getSelection();
    selection.removeAllRanges();
    selection.addRange(range);
    try {
      if (document.execCommand('copy')) {
        selection.removeAllRanges();
        return true;
      }
    } catch { /* Leave the command selected for manual copying. */ }
    return false;
  }
}
document.querySelectorAll('.command button').forEach(button => {
  let timer;
  const label = button.querySelector('span');
  button.addEventListener('click', async () => {
    const copied = await copyCommand(button.previousElementSibling);
    clearTimeout(timer);
    label.textContent = copied ? 'Copied!' : 'Press Ctrl+C';
    button.classList.toggle('copied', copied);
    timer = setTimeout(() => {
      label.textContent = 'Copy';
      button.classList.remove('copied');
    }, 2300);
  });
});

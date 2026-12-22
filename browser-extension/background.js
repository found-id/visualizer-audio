// Passes messages between the music tabs and Cobra Audio on this computer. Nothing goes anywhere else.
const BASE = 'http://127.0.0.1:19847';
const client = Math.random().toString(36).slice(2, 10); // tells several browser profiles apart

async function post(path, body) {
  // text/plain keeps this a simple request; Cobra checks the Origin itself.
  const r = await fetch(BASE + path, { method: 'POST', cache: 'no-store', body: JSON.stringify(body) });
  if (!r.ok) throw new Error(String(r.status));
  return r.json();
}

// Button presses arrive through a waiting request, so they also reach a tab in the background, whose
// own timers may only run once a minute.
let polling = false;
async function poll() {
  if (polling) return;
  polling = true;
  try {
    for (;;) {
      const { cmds } = await post('/api/ext-poll', { client });
      for (const c of cmds || []) {
        chrome.tabs.sendMessage(c.tab, { type: 'COBRA_COMMAND', cmd: c.cmd }).catch(() => {});
      }
    }
  } catch (_) {
    // Cobra is closed; the next report starts the loop again.
  } finally {
    polling = false;
  }
}

chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (!msg) return false;
  if (msg.type === 'COBRA_MEDIA' && sender.tab) {
    post('/api/now-playing', { client, tab: sender.tab.id, ...(msg.state || {}) })
      .then(poll)
      .catch(() => {});
    return false;
  }
  if (msg.type !== 'COBRA_YT_AD_STATE') return false;
  fetch(`${BASE}/api/yt-ad?active=${msg.active ? 1 : 0}&skippable=${msg.skippable ? 1 : 0}`, { cache: 'no-store' })
    .then((r) => (r.ok ? r.json() : { skip: false }))
    .then((data) => sendResponse({ skip: Boolean(data && data.skip) }))
    .catch(() => sendResponse({ skip: false }));
  return true;
});

chrome.tabs.onRemoved.addListener((tab) => {
  post('/api/now-playing', { client, tab }).catch(() => {});
});

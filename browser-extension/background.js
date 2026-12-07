chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  if (!msg || msg.type !== 'COBRA_YT_AD_STATE') return false;
  const active = msg.active ? 1 : 0;
  const skippable = msg.skippable ? 1 : 0;
  fetch(`http://127.0.0.1:19847/api/yt-ad?active=${active}&skippable=${skippable}`, {
    cache: 'no-store',
  })
    .then((r) => (r.ok ? r.json() : { skip: false }))
    .then((data) => sendResponse({ skip: Boolean(data && data.skip) }))
    .catch(() => sendResponse({ skip: false }));
  return true;
});

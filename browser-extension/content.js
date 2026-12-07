(() => {
  const SKIP_SELECTORS = [
    '.ytp-skip-ad-button',
    '.ytp-ad-skip-button-modern',
    '.ytp-ad-skip-button',
    '.ytp-ad-skip-button-slot button',
    '.ytp-ad-skip-button-container button',
    'button[id^="skip-button"]',
    '#movie_player button[aria-label*="Skip" i]',
    '#movie_player button[aria-label*="Lewati" i]',
  ];

  function findVisibleSkipButton() {
    for (const sel of SKIP_SELECTORS) {
      const btns = document.querySelectorAll(sel);
      for (const btn of btns) {
        if (!btn || btn.disabled || btn.getAttribute('aria-disabled') === 'true') continue;
        const style = window.getComputedStyle(btn);
        if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') continue;
        const rect = btn.getBoundingClientRect();
        if (rect.width > 0 && rect.height > 0) return btn;
      }
    }
    return null;
  }

  function isAdActive() {
    const player = document.querySelector('#movie_player');
    if (player && (player.classList.contains('ad-showing') || player.classList.contains('ad-interrupting'))) {
      return true;
    }
    return Boolean(document.querySelector('.ytp-ad-player-overlay, .ytp-ad-preview-container'));
  }

  function triggerSkipClick(btn) {
    if (!btn) return;
    const target = btn.closest('button') || btn;
    const opts = { bubbles: true, cancelable: true, view: window, button: 0, buttons: 1 };
    const clickEl = target.querySelector('span, div') || target;
    try {
      clickEl.dispatchEvent(new PointerEvent('pointerdown', opts));
      clickEl.dispatchEvent(new MouseEvent('mousedown', opts));
      clickEl.dispatchEvent(new PointerEvent('pointerup', opts));
      clickEl.dispatchEvent(new MouseEvent('mouseup', opts));
    } catch (_) {}
    target.click();

    // YouTube often ignores synthetic clicks (event.isTrusted === false).
    // Since the skip button is already visible & user explicitly clicked "Lewati Iklan",
    // finish the ad video playback if the ad is still active after 120ms.
    setTimeout(() => {
      if (!isAdActive()) return;
      const retryBtn = findVisibleSkipButton();
      if (retryBtn) {
        try { retryBtn.click(); } catch (_) {}
      }
      const video = document.querySelector('#movie_player video.html5-main-video, video.html5-main-video');
      if (video && Number.isFinite(video.duration) && video.duration > 0) {
        try {
          video.currentTime = Math.max(0, video.duration - 0.05);
        } catch (_) {}
      }
    }, 120);
  }

  let lastSentAt = 0;
  let lastActive = false;
  let lastSkippable = false;

  function tick() {
    const active = isAdActive();
    const skipBtn = active ? findVisibleSkipButton() : null;
    const skippable = Boolean(skipBtn);
    const now = Date.now();
    const changed = active !== lastActive || skippable !== lastSkippable;
    const interval = active ? 300 : 1500;

    if (!changed && now - lastSentAt < interval) return;
    lastSentAt = now;
    lastActive = active;
    lastSkippable = skippable;

    try {
      chrome.runtime.sendMessage(
        { type: 'COBRA_YT_AD_STATE', active, skippable },
        (resp) => {
          if (chrome.runtime.lastError) return;
          if (resp && resp.skip) {
            const btn = findVisibleSkipButton();
            if (btn) triggerSkipClick(btn);
          }
        }
      );
    } catch (_) {}
  }

  setInterval(tick, 300);
})();

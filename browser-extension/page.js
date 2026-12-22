// Runs inside the page itself: only there the site's own media session and players are visible.
// Reads what is playing and presses the site's own next/previous/seek handlers. Nothing is stored.
(() => {
  const session = navigator.mediaSession;
  if (!session || window.__cobraBridge) return;
  Object.defineProperty(window, '__cobraBridge', { value: true });

  const players = new Set(); // includes players that are never added to the page (Spotify, SoundCloud)
  const handlers = {};
  let positionState = null;

  const play = HTMLMediaElement.prototype.play;
  HTMLMediaElement.prototype.play = function (...args) {
    players.add(this);
    return play.apply(this, args);
  };
  const setHandler = MediaSession.prototype.setActionHandler;
  MediaSession.prototype.setActionHandler = function (action, fn) {
    handlers[action] = fn;
    return setHandler.call(this, action, fn);
  };
  const setPosition = MediaSession.prototype.setPositionState;
  if (setPosition) {
    MediaSession.prototype.setPositionState = function (state) {
      positionState = state && state.duration > 0 ? { ...state, at: performance.now() } : null;
      return setPosition.apply(this, arguments);
    };
  }

  const finite = (n) => (Number.isFinite(n) && n > 0 ? n : 0);

  function currentPlayer() {
    document.querySelectorAll('video, audio').forEach((el) => players.add(el));
    let best = null;
    let bestScore = 0;
    for (const el of players) {
      if (!el.currentSrc && !el.srcObject) continue;
      // A muted preview (hovered thumbnail) is not the song.
      const audible = !el.muted && el.volume > 0;
      const score = (audible ? 4 : 0) + (el.paused ? 0 : 2) + Math.min(1, finite(el.duration) / 3600);
      if (score > bestScore) [best, bestScore] = [el, score];
    }
    return best;
  }

  function bestArtwork(list) {
    let url = '';
    let size = -1;
    for (const a of list || []) {
      const px = parseInt(a.sizes, 10) || 0;
      if (a.src && px >= size) [url, size] = [a.src, px];
    }
    return url;
  }

  function read() {
    const meta = session.metadata;
    if (!meta || !meta.title) return null;
    const el = currentPlayer();
    // A restored tab can wait at 0 for ever while it says it plays; it must not take over from a real song.
    const playing = el ? !el.paused && !el.ended && el.currentTime > 0 : session.playbackState === 'playing';
    let position = el ? finite(el.currentTime) : 0;
    let duration = el ? finite(el.duration) : 0;
    if (positionState && (!el || !duration)) {
      duration = finite(positionState.duration);
      const run = playing ? ((performance.now() - positionState.at) / 1000) * (positionState.playbackRate || 1) : 0;
      position = Math.min(duration, finite(positionState.position) + run);
    }
    return {
      title: meta.title,
      artist: meta.artist || '',
      album: meta.album || '',
      art: bestArtwork(meta.artwork),
      playing,
      position,
      duration,
    };
  }

  let lastSent = '';
  let lastSentAt = 0;
  let lastPosition = 0;
  function report(force) {
    const s = read();
    const now = performance.now();
    const sig = s ? [s.title, s.artist, s.album, s.art, s.playing, Math.round(s.duration)].join('\n') : '';
    const expected = lastPosition + (s && s.playing ? (now - lastSentAt) / 1000 : 0);
    const jumped = s && Math.abs(s.position - expected) > 0.4;
    if (!force && sig === lastSent && !jumped && now - lastSentAt < 900) return;
    if (!s && !lastSent) return;
    [lastSent, lastSentAt, lastPosition] = [sig, now, s ? s.position : 0];
    window.postMessage({ cobra: 'media', state: s }, location.origin);
  }

  function press(action, details, selectors) {
    if (typeof handlers[action] === 'function') {
      handlers[action]({ action, ...details });
      return;
    }
    const btn = selectors && document.querySelector(selectors);
    if (btn) btn.click();
  }

  function command(cmd) {
    const el = currentPlayer();
    const paused = el ? el.paused : session.playbackState !== 'playing';
    if (cmd === 'playpause') cmd = paused ? 'play' : 'pause';
    if (cmd === 'play' || cmd === 'pause') {
      if (typeof handlers[cmd] === 'function') handlers[cmd]({ action: cmd });
      else if (el) cmd === 'play' ? play.call(el).catch(() => {}) : el.pause();
    } else if (cmd === 'next') {
      press('nexttrack', {}, '.ytp-next-button, ytmusic-player-bar .next-button');
    } else if (cmd === 'prev') {
      press('previoustrack', {}, '.ytp-prev-button, ytmusic-player-bar .previous-button');
    } else if (cmd.startsWith('seek:')) {
      const seekTime = Number(cmd.slice(5));
      if (!Number.isFinite(seekTime)) return;
      if (typeof handlers.seekto === 'function') handlers.seekto({ action: 'seekto', seekTime });
      else if (el) el.currentTime = seekTime;
    }
    setTimeout(() => report(true), 60);
  }

  window.addEventListener('message', (e) => {
    if (e.source !== window || !e.data || e.data.cobra !== 'command') return;
    try {
      command(String(e.data.cmd));
    } catch (_) {}
  });
  for (const type of ['play', 'playing', 'pause', 'seeked', 'loadedmetadata', 'ended']) {
    document.addEventListener(type, () => setTimeout(report, 30), true);
  }
  setInterval(report, 500);
})();

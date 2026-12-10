// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Window Edge-Handoff: Client-side projection renderer & low-latency input forwarder.

(function () {
  'use strict';

  let currentWindowId = null;
  let currentTitle = 'Remote Window';
  let targetWidth = 1024;
  let targetHeight = 768;

  const titleEl = document.getElementById('projection-title');
  const btnReturn = document.getElementById('btn-return');
  const btnClose = document.getElementById('btn-close');
  const canvas = document.getElementById('projection-canvas');
  const overlay = document.getElementById('projection-overlay');
  const ctx = canvas.getContext('2d');

  let lastX = 0;
  let lastY = 0;
  let isFocused = false;
  let currentSource = '';

  function updateProjection(data) {
    if (!data) return;
    currentWindowId = data.id || currentWindowId;
    currentTitle = data.title || currentTitle;
    targetWidth = data.width || targetWidth;
    targetHeight = data.height || targetHeight;

    if (titleEl) titleEl.textContent = currentTitle;
    document.title = `GlideDesk — ${currentTitle}`;

    canvas.width = targetWidth;
    canvas.height = targetHeight;

    renderCanvasPlaceholder();
    if (overlay) {
      overlay.classList.add('hidden');
    }
  }

  function renderCanvasPlaceholder() {
    if (!ctx) return;
    // Dark background with subtle grid
    ctx.fillStyle = '#0f172a';
    ctx.fillRect(0, 0, canvas.width, canvas.height);

    ctx.strokeStyle = '#1e293b';
    ctx.lineWidth = 1;
    const step = 40;
    for (let x = 0; x < canvas.width; x += step) {
      ctx.beginPath();
      ctx.moveTo(x, 0);
      ctx.lineTo(x, canvas.height);
      ctx.stroke();
    }
    for (let y = 0; y < canvas.height; y += step) {
      ctx.beginPath();
      ctx.moveTo(0, y);
      ctx.lineTo(canvas.width, y);
      ctx.stroke();
    }

    // App title card in center
    ctx.fillStyle = '#f8fafc';
    ctx.font = 'bold 24px -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif';
    ctx.textAlign = 'center';
    ctx.fillText(currentTitle, canvas.width / 2, canvas.height / 2 - 20);

    ctx.fillStyle = '#94a3b8';
    ctx.font = '14px -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif';
    ctx.fillText(`${targetWidth} × ${targetHeight} • Active Single-Window Handoff`, canvas.width / 2, canvas.height / 2 + 15);
    ctx.fillText('Mouse and keyboard inputs forwarded to source machine', canvas.width / 2, canvas.height / 2 + 40);
  }

  function returnToSource() {
    if (currentWindowId && window.glidedesk && window.glidedesk.returnWindow) {
      window.glidedesk.returnWindow(currentWindowId).catch(console.error);
    }
    if (window.glidedesk && window.glidedesk.hideProjectionWindow) {
      window.glidedesk.hideProjectionWindow().catch(console.error);
    }
  }

  if (btnReturn) btnReturn.addEventListener('click', returnToSource);
  if (btnClose) btnClose.addEventListener('click', returnToSource);

  // F11 fills the screen and leaves it again; Escape goes back to a window.
  let fullScreen = false;
  window.addEventListener('keydown', (e) => {
    if (e.key === 'F11') {
      e.preventDefault();
      fullScreen = !fullScreen;
      if (window.glidedesk && window.glidedesk.setProjectionFullscreen) {
        window.glidedesk.setProjectionFullscreen(fullScreen).catch(() => {});
      }
    } else if (e.key === 'Escape' && fullScreen) {
      fullScreen = false;
      if (window.glidedesk && window.glidedesk.setProjectionFullscreen) {
        window.glidedesk.setProjectionFullscreen(false).catch(() => {});
      }
    }
  });

  // Setup input forwarding
  canvas.addEventListener('mouseenter', (e) => {
    isFocused = true;
    lastX = e.clientX;
    lastY = e.clientY;
  });

  canvas.addEventListener('mouseleave', () => {
    isFocused = false;
  });

  canvas.addEventListener('mousemove', (e) => {
    if (!isFocused || !window.glidedesk || !window.glidedesk.sendWireMessage) return;
    const dx = e.clientX - lastX;
    const dy = e.clientY - lastY;
    lastX = e.clientX;
    lastY = e.clientY;

    if (dx !== 0 || dy !== 0) {
      window.glidedesk.sendWireMessage({
        t: 'k.mm',
        dx: dx,
        dy: dy,
      }).catch(() => {});
    }
  });

  canvas.addEventListener('mousedown', (e) => {
    if (!window.glidedesk || !window.glidedesk.sendWireMessage) return;
    const btn = e.button === 0 ? 0 : e.button === 2 ? 1 : 2;
    window.glidedesk.sendWireMessage({
      t: 'k.md',
      b: btn,
    }).catch(() => {});
  });

  canvas.addEventListener('mouseup', (e) => {
    if (!window.glidedesk || !window.glidedesk.sendWireMessage) return;
    const btn = e.button === 0 ? 0 : e.button === 2 ? 1 : 2;
    window.glidedesk.sendWireMessage({
      t: 'k.mu',
      b: btn,
    }).catch(() => {});
  });

  canvas.addEventListener('wheel', (e) => {
    if (!window.glidedesk || !window.glidedesk.sendWireMessage) return;
    e.preventDefault();
    window.glidedesk.sendWireMessage({
      t: 'k.wh',
      dx: -e.deltaX,
      dy: -e.deltaY,
    }).catch(() => {});
  }, { passive: false });

  canvas.addEventListener('contextmenu', (e) => {
    e.preventDefault();
  });

  window.addEventListener('keydown', (e) => {
    if (e.isComposing || e.keyCode === 229) return;
    if (!isFocused || !window.glidedesk || !window.glidedesk.sendWireMessage) return;
    window.glidedesk.sendWireMessage({
      t: 'k.kd',
      vk: e.keyCode,
    }).catch(() => {});
  });

  window.addEventListener('keyup', (e) => {
    if (e.isComposing || e.keyCode === 229) return;
    if (!isFocused || !window.glidedesk || !window.glidedesk.sendWireMessage) return;
    window.glidedesk.sendWireMessage({
      t: 'k.ku',
      vk: e.keyCode,
    }).catch(() => {});
  });

  // Offscreen IME composition sink so Korean/Chinese/Japanese IME text commits cleanly to phone windows (#447).
  const ime = document.createElement('textarea');
  ime.setAttribute('aria-hidden', 'true');
  ime.tabIndex = -1;
  ime.style.cssText = 'position:fixed;left:-1000px;top:0;width:10px;height:10px;opacity:0;pointer-events:none';
  document.body.appendChild(ime);
  const forwardPhoneText = (text) => {
    if (currentSource === 'phone' && text && window.glidedesk && window.glidedesk.phoneInjectText) {
      window.glidedesk.phoneInjectText(String(text).slice(0, 1000)).catch(() => {});
    }
  };
  ime.addEventListener('compositionend', (e) => {
    forwardPhoneText(e.data);
    setTimeout(() => { ime.value = ''; }, 0);
  });
  ime.addEventListener('beforeinput', (e) => {
    if (currentSource !== 'phone' || e.inputType === 'insertCompositionText') return;
    e.preventDefault();
    if (e.inputType === 'insertText') {
      forwardPhoneText(e.data);
    } else if ((e.inputType === 'insertLineBreak' || e.inputType === 'insertParagraph') && window.glidedesk && window.glidedesk.sendWireMessage) {
      window.glidedesk.sendWireMessage({ t: 'k.kd', vk: 13 }).catch(() => {});
      window.glidedesk.sendWireMessage({ t: 'k.ku', vk: 13 }).catch(() => {});
    }
  });
  const imeFocus = () => { if (currentSource === 'phone' && document.activeElement !== ime) ime.focus({ preventScroll: true }); };
  window.addEventListener('focus', imeFocus);
  document.addEventListener('pointerup', () => setTimeout(imeFocus, 0));

  // URL query fallback initialization
  const params = new URLSearchParams(window.location.search);
  if (params.has('id')) {
    updateProjection({
      id: params.get('id'),
      title: params.get('title') || 'Remote Window',
      width: parseInt(params.get('w') || '1024', 10),
      height: parseInt(params.get('h') || '768', 10),
    });
  }

  // Tell the app the picture's real size once per distinct size, so it can give the window the
  // picture's shape (../docs/ui.md, spec 005 FR-005). The app ignores it once the person has sized
  // the window themselves.
  let reportedSize = '';
  function reportSize(w, h, source) {
    const key = `${w}x${h}`;
    if (!w || !h || key === reportedSize) return;
    reportedSize = key;
    if (window.glidedesk && window.glidedesk.projectionFrameSize) {
      window.glidedesk.projectionFrameSize(w, h, source === 'phone' ? 'phone' : 'computer').catch(() => {});
    }
  }

  // Register Tauri event listeners
  if (window.glidedesk) {
    // The other computer's screen, one picture per frame.
    if (window.glidedesk.onScreenReceived) {
      let decoding = false;
      let pendingPayload = null;
      const img = new Image();

      function processNextFrame() {
        if (!pendingPayload || decoding) return;
        const payload = pendingPayload;
        pendingPayload = null;
        decoding = true;

        const src = payload && (payload.frame || payload.png || payload.data);
        if (!src || typeof src !== 'string' || src.indexOf('data:image/') !== 0) {
          decoding = false;
          return;
        }

        img.onload = () => {
          decoding = false;
          if (canvas.width !== img.width || canvas.height !== img.height) {
            canvas.width = img.width;
            canvas.height = img.height;
          }
          currentSource = payload.source === 'phone' ? 'phone' : 'computer';
          reportSize(img.width, img.height, payload.source);
          if (ctx) ctx.drawImage(img, 0, 0);
          if (overlay) overlay.classList.add('hidden');
          document.title = `GlideDesk — ${currentTitle}`;
          if (pendingPayload) {
            processNextFrame();
          }
        };

        img.onerror = () => {
          decoding = false;
          if (pendingPayload) {
            processNextFrame();
          }
        };

        img.src = src;
      }

      window.glidedesk.onScreenReceived((payload) => {
        pendingPayload = payload;
        processNextFrame();
      });
    }
    if (window.glidedesk.onProjectionSetup) {
      window.glidedesk.onProjectionSetup((payload) => updateProjection(payload));
    }
    if (window.glidedesk.onWindowHandoffOffer) {
      window.glidedesk.onWindowHandoffOffer((payload) => updateProjection(payload));
    }
    if (window.glidedesk.onWindowHandoffReturn) {
      window.glidedesk.onWindowHandoffReturn((payload) => {
        if (!payload || payload.id === currentWindowId) {
          if (window.glidedesk.hideProjectionWindow) {
            window.glidedesk.hideProjectionWindow();
          }
        }
      });
    }
  }
})();

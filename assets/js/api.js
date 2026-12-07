/* FluxDrive 前端基础库：API 封装、缓存、UI 组件与格式化工具。 */
(function () {
  'use strict';

  const TOKEN_KEY = 'flux_token';
  const cache = new Map();

  function token() {
    return localStorage.getItem(TOKEN_KEY) || '';
  }

  function setToken(value) {
    if (value) localStorage.setItem(TOKEN_KEY, value);
    else localStorage.removeItem(TOKEN_KEY);
  }

  async function request(path, options) {
    options = options || {};
    const method = (options.method || 'GET').toUpperCase();
    const cacheTtl = options.cacheTtl === undefined ? 0 : options.cacheTtl;
    const key = method + ' ' + path;
    if (method === 'GET' && cacheTtl > 0) {
      const hit = cache.get(key);
      if (hit && Date.now() - hit.at < cacheTtl) return hit.data;
    }
    const headers = Object.assign({}, options.headers || {});
    const current = token();
    if (current) headers['Authorization'] = 'Bearer ' + current;
    let body = options.body;
    if (body !== undefined && body !== null && !(body instanceof FormData) && typeof body !== 'string') {
      headers['Content-Type'] = 'application/json';
      body = JSON.stringify(body);
    }
    let response;
    try {
      response = await fetch(path, {
        method: method,
        headers: headers,
        body: body,
        credentials: 'same-origin',
        signal: options.signal
      });
    } catch (err) {
      throw new Error('网络请求失败：' + (err && err.message ? err.message : err));
    }
    if (response.status === 401 && path.indexOf('/api/auth/login') !== 0) {
      const hadToken = !!token();
      setToken('');
      if (hadToken) window.dispatchEvent(new CustomEvent('flux:unauthorized'));
      throw new Error('登录已过期，请重新登录');
    }
    const contentType = response.headers.get('content-type') || '';
    if (!response.ok) {
      let message = response.status + ' ' + response.statusText;
      try {
        if (contentType.indexOf('json') >= 0) {
          const payload = await response.json();
          message = payload.message || message;
        } else {
          const text = await response.text();
          if (text) message = text.slice(0, 300);
        }
      } catch (err) { /* ignore */ }
      throw new Error(message);
    }
    if (options.raw) return response;
    let data;
    if (contentType.indexOf('application/json') >= 0) {
      const payload = await response.json();
      if (payload && typeof payload.code === 'number') {
        if (payload.code !== 0) throw new Error(payload.message || '请求失败');
        data = payload.data;
      } else {
        data = payload;
      }
    } else {
      data = await response.text();
    }
    if (method === 'GET' && cacheTtl > 0) cache.set(key, { data: data, at: Date.now() });
    return data;
  }

  function upload(path, file, onProgress) {
    return new Promise(function (resolve, reject) {
      const xhr = new XMLHttpRequest();
      xhr.open('POST', path, true);
      const current = token();
      if (current) xhr.setRequestHeader('Authorization', 'Bearer ' + current);
      xhr.withCredentials = true;
      if (xhr.upload && onProgress) {
        xhr.upload.onprogress = function (event) {
          if (event.lengthComputable) onProgress(event.loaded / event.total);
        };
      }
      xhr.onload = function () {
        let payload = null;
        try { payload = JSON.parse(xhr.responseText); } catch (err) { /* ignore */ }
        if (xhr.status >= 200 && xhr.status < 300) {
          if (payload && typeof payload.code === 'number' && payload.code !== 0) {
            reject(new Error(payload.message || '上传失败'));
          } else {
            resolve(payload ? payload.data : null);
          }
        } else if (xhr.status === 401) {
          setToken('');
          window.dispatchEvent(new CustomEvent('flux:unauthorized'));
          reject(new Error('登录已过期'));
        } else {
          reject(new Error((payload && payload.message) || ('上传失败：HTTP ' + xhr.status)));
        }
      };
      xhr.onerror = function () { reject(new Error('上传网络错误')); };
      xhr.send(file);
    });
  }

  function connectEvents(onEvent, onState) {
    if (!window.EventSource) return null;
    let source;
    try {
      source = new EventSource('/api/events/stream');
    } catch (err) {
      return null;
    }
    source.addEventListener('file', function (event) {
      try { onEvent(JSON.parse(event.data)); } catch (err) { /* ignore */ }
    });
    source.onopen = function () { if (onState) onState('open'); };
    source.onerror = function () { if (onState) onState('error'); };
    return source;
  }

  function invalidate(prefix) {
    for (const key of Array.from(cache.keys())) {
      if (!prefix || key.indexOf(prefix) >= 0) cache.delete(key);
    }
  }

  function h(tag, props) {
    const el = document.createElement(tag);
    if (props) {
      Object.keys(props).forEach(function (key) {
        const value = props[key];
        if (value === undefined || value === null) return;
        if (key === 'class' || key === 'className') el.className = value;
        else if (key === 'text') el.textContent = value;
        else if (key === 'html') el.innerHTML = value;
        else if (key === 'dataset') Object.assign(el.dataset, value);
        else if (key.indexOf('on') === 0 && typeof value === 'function') {
          el.addEventListener(key.slice(2).toLowerCase(), value);
        } else if (key in el && key !== 'list') {
          try { el[key] = value; } catch (err) { el.setAttribute(key, value); }
        } else {
          el.setAttribute(key, value);
        }
      });
    }
    for (let i = 2; i < arguments.length; i++) {
      const child = arguments[i];
      if (child === null || child === undefined) continue;
      if (Array.isArray(child)) {
        child.forEach(function (item) {
          if (item === null || item === undefined) return;
          el.appendChild(typeof item === 'string' ? document.createTextNode(item) : item);
        });
      } else {
        el.appendChild(typeof child === 'string' ? document.createTextNode(child) : child);
      }
    }
    return el;
  }

  function escapeHtml(value) {
    return String(value === undefined || value === null ? '' : value)
      .replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;').replace(/'/g, '&#39;');
  }

  function formatBytes(bytes) {
    const n = Number(bytes) || 0;
    if (n <= 0) return '0 B';
    const units = ['B', 'KB', 'MB', 'GB', 'TB', 'PB'];
    const idx = Math.min(Math.floor(Math.log(n) / Math.log(1024)), units.length - 1);
    const value = n / Math.pow(1024, idx);
    return value.toFixed(value >= 100 || idx === 0 ? 0 : value >= 10 ? 1 : 2) + ' ' + units[idx];
  }

  function formatSpeed(bytes) {
    const n = Number(bytes) || 0;
    if (n <= 0) return '0 B/s';
    return formatBytes(n) + '/s';
  }

  function formatTime(value) {
    if (!value) return '-';
    const date = typeof value === 'number' ? new Date(value) : new Date(String(value));
    if (isNaN(date.getTime())) return String(value);
    const pad = function (n) { return n < 10 ? '0' + n : String(n); };
    return date.getFullYear() + '-' + pad(date.getMonth() + 1) + '-' + pad(date.getDate()) +
      ' ' + pad(date.getHours()) + ':' + pad(date.getMinutes()) + ':' + pad(date.getSeconds());
  }

  function timeAgo(value) {
    if (!value) return '-';
    const date = typeof value === 'number' ? new Date(value) : new Date(String(value));
    const diff = Math.floor((Date.now() - date.getTime()) / 1000);
    if (isNaN(diff)) return String(value);
    if (diff < 60) return diff + ' 秒前';
    if (diff < 3600) return Math.floor(diff / 60) + ' 分钟前';
    if (diff < 86400) return Math.floor(diff / 3600) + ' 小时前';
    if (diff < 86400 * 30) return Math.floor(diff / 86400) + ' 天前';
    return formatTime(value);
  }

  function duration(seconds) {
    const n = Math.max(0, Number(seconds) || 0);
    const days = Math.floor(n / 86400);
    const hours = Math.floor((n % 86400) / 3600);
    const minutes = Math.floor((n % 3600) / 60);
    if (days > 0) return days + ' 天 ' + hours + ' 小时';
    if (hours > 0) return hours + ' 小时 ' + minutes + ' 分';
    if (minutes > 0) return minutes + ' 分';
    return Math.floor(n) + ' 秒';
  }

  function toast(message, type) {
    let container = document.querySelector('.toast-container');
    if (!container) {
      container = h('div', { class: 'toast-container' });
      document.body.appendChild(container);
    }
    const item = h('div', { class: 'toast' + (type ? ' toast--' + type : '') });
    item.appendChild(h('span', { text: type === 'success' ? '✓' : type === 'error' ? '✕' : type === 'warning' ? '!' : 'ℹ' }));
    item.appendChild(h('span', { text: message, class: 'flex-1' }));
    container.appendChild(item);
    setTimeout(function () {
      item.style.opacity = '0';
      item.style.transition = 'opacity .2s';
      setTimeout(function () { item.remove(); }, 220);
    }, type === 'error' ? 6000 : 4000);
  }

  function modal(options) {
    options = options || {};
    const backdrop = h('div', { class: 'modal-backdrop' });
    const box = h('div', { class: 'modal' + (options.wide ? ' modal--wide' : '') });
    const head = h('div', { class: 'modal__head' });
    head.appendChild(h('h3', { class: 'modal__title', text: options.title || '' }));
    const closeButton = h('button', { class: 'topcoat-icon-button--quiet', type: 'button', title: '关闭', text: '✕' });
    closeButton.addEventListener('click', close);
    head.appendChild(closeButton);
    box.appendChild(head);
    const body = h('div', { class: 'modal__body' });
    if (options.body instanceof Node) body.appendChild(options.body);
    else if (typeof options.body === 'string') body.innerHTML = options.body;
    box.appendChild(body);
    let footer = null;
    if (options.footer !== false) {
      footer = h('div', { class: 'modal__foot' });
      const actions = options.actions || [];
      actions.forEach(function (action) {
        const button = h('button', {
          class: 'topcoat-button' + (action.primary ? ' topcoat-button--cta' : action.danger ? ' topcoat-button--danger' : ''),
          type: 'button',
          text: action.label
        });
        button.addEventListener('click', function () {
          if (action.onClick) action.onClick({ close: close, button: button });
          else close();
        });
        footer.appendChild(button);
      });
      box.appendChild(footer);
    }
    backdrop.appendChild(box);
    backdrop.addEventListener('mousedown', function (event) {
      if (event.target === backdrop) close();
    });
    document.body.appendChild(backdrop);
    function close() {
      if (!backdrop.parentNode) return;
      backdrop.remove();
      document.removeEventListener('keydown', onKey);
    }
    function onKey(event) {
      if (event.key === 'Escape') close();
    }
    document.addEventListener('keydown', onKey);
    setTimeout(function () {
      const focusable = box.querySelector('input,select,textarea,button');
      if (focusable) focusable.focus();
    }, 30);
    return { close: close, body: body, footer: footer, root: box, backdrop: backdrop };
  }

  function confirm(message, options) {
    options = options || {};
    return new Promise(function (resolve) {
      let settled = false;
      const dialog = modal({
        title: options.title || '确认操作',
        body: h('p', { text: message, class: 'mb-0' }),
        actions: [
          { label: options.cancelText || '取消', onClick: function () { settled = true; dialog.close(); resolve(false); } },
          { label: options.confirmText || '确定', primary: !options.danger, danger: options.danger, onClick: function () { settled = true; dialog.close(); resolve(true); } }
        ]
      });
      dialog.backdrop.addEventListener('mousedown', function (event) {
        if (event.target === dialog.backdrop && !settled) settle(false);
      });
      function settle(value) { settled = true; resolve(value); }
      const observer = new MutationObserver(function () {
        if (!document.body.contains(dialog.backdrop) && !settled) { settled = true; observer.disconnect(); resolve(false); }
      });
      observer.observe(document.body, { childList: true });
    });
  }

  function prompt(title, label, value, options) {
    options = options || {};
    return new Promise(function (resolve) {
      const input = h('input', { class: 'topcoat-text-input', value: value || '', placeholder: options.placeholder || '' });
      const body = h('div', null, h('label', { text: label }), input);
      let settled = false;
      const dialog = modal({
        title: title,
        body: body,
        actions: [
          { label: '取消', onClick: function () { settled = true; dialog.close(); resolve(null); } },
          { label: '确定', primary: true, onClick: function () { settled = true; dialog.close(); resolve(input.value.trim()); } }
        ]
      });
      input.addEventListener('keydown', function (event) {
        if (event.key === 'Enter') { event.preventDefault(); settled = true; dialog.close(); resolve(input.value.trim()); }
      });
      dialog.backdrop.addEventListener('mousedown', function (event) {
        if (event.target === dialog.backdrop && !settled) { settled = true; resolve(null); }
      });
    });
  }

  function badge(text, type) {
    return '<span class="topcoat-badge' + (type ? ' topcoat-badge--' + type : '') + '">' + escapeHtml(text) + '</span>';
  }

  function progress(percent, type) {
    const pct = Math.max(0, Math.min(100, Number(percent) || 0));
    return '<div class="topcoat-progress"><div class="topcoat-progress__bar' + (type ? ' topcoat-progress__bar--' + type : '') + '" style="width:' + pct.toFixed(1) + '%"></div></div>';
  }

  function statusBadge(status) {
    const map = {
      done: ['已完成', 'success'], running: ['运行中', 'info'], pending: ['排队中', 'warning'],
      paused: ['已暂停', 'warning'], failed: ['失败', 'error'], canceled: ['已取消', 'error'],
      mounted: ['已挂载', 'success'], disabled: ['已停用', ''], enabled: ['已启用', 'success'],
      ready: ['待挂载', 'warning']
    };
    const item = map[status] || [status || '未知', ''];
    return badge(item[0], item[1]);
  }

  function virtualList(container, items, rowHeight, renderRow) {
    container.classList.add('virtual-list');
    container.innerHTML = '';
    const viewport = h('div', { class: 'virtual-viewport' });
    const spacer = h('div', { style: 'position:relative;height:' + (items.length * rowHeight) + 'px' });
    viewport.appendChild(spacer);
    container.appendChild(viewport);
    let start = -1, end = -1;
    function render() {
      const top = viewport.scrollTop;
      const height = viewport.clientHeight || 420;
      const first = Math.max(0, Math.floor(top / rowHeight) - 6);
      const last = Math.min(items.length, first + Math.ceil(height / rowHeight) + 12);
      if (first === start && last === end) return;
      start = first; end = last;
      spacer.innerHTML = '';
      for (let i = first; i < last; i++) {
        const row = renderRow(items[i], i);
        row.style.position = 'absolute';
        row.style.left = '0';
        row.style.right = '0';
        row.style.top = (i * rowHeight) + 'px';
        row.style.height = rowHeight + 'px';
        spacer.appendChild(row);
      }
    }
    viewport.addEventListener('scroll', render);
    requestAnimationFrame(render);
    return {
      refresh: function () { start = -1; end = -1; spacer.style.height = (items.length * rowHeight) + 'px'; render(); }
    };
  }

  function debounce(fn, wait) {
    let timer = null;
    return function () {
      const args = arguments, ctx = this;
      clearTimeout(timer);
      timer = setTimeout(function () { fn.apply(ctx, args); }, wait);
    };
  }

  function joinPath(dir, name) {
    if (!dir || dir === '/') return '/' + name;
    return dir.replace(/\/+$/, '') + '/' + name;
  }

  function parentPath(path) {
    const trimmed = String(path || '/').replace(/\/+$/, '');
    const idx = trimmed.lastIndexOf('/');
    if (idx <= 0) return '/';
    return trimmed.slice(0, idx);
  }

  window.FluxAPI = {
    token: token, setToken: setToken, request: request, upload: upload,
    connectEvents: connectEvents, invalidate: invalidate,
    get: function (path, opts) { return request(path, Object.assign({ method: 'GET' }, opts || {})); },
    post: function (path, body, opts) { return request(path, Object.assign({ method: 'POST', body: body }, opts || {})); },
    put: function (path, body, opts) { return request(path, Object.assign({ method: 'PUT', body: body }, opts || {})); },
    del: function (path, opts) { return request(path, Object.assign({ method: 'DELETE' }, opts || {})); }
  };

  window.FluxUI = {
    h: h, escapeHtml: escapeHtml, formatBytes: formatBytes, formatSpeed: formatSpeed,
    formatTime: formatTime, timeAgo: timeAgo, duration: duration, toast: toast,
    modal: modal, confirm: confirm, prompt: prompt, badge: badge, progress: progress,
    statusBadge: statusBadge, virtualList: virtualList, debounce: debounce,
    joinPath: joinPath, parentPath: parentPath
  };
})();

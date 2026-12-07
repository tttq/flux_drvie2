/* FluxDrive 管理后台 SPA 外壳、路由与登录。 */
(function () {
  'use strict';

  const api = window.FluxAPI;
  const ui = window.FluxUI;
  const h = ui.h;

  const routes = [
    { id: 'dashboard', title: '仪表盘', icon: '▦', desc: '系统状态、容量与实时带宽' },
    { id: 'storage', title: '云盘管理', icon: '☁', desc: '接入与管理多云存储' },
    { id: 'mount', title: '挂载管理', icon: '⇄', desc: 'FUSE 挂载点与 WebDAV 出口' },
    { id: 'task', title: '任务中心', icon: '⇅', desc: '跨云复制、进度与断点续传' },
    { id: 'webdav', title: 'WebDAV', icon: '🔗', desc: 'WebDAV 服务、账号与访问日志' },
    { id: 'setting', title: '系统设置', icon: '⚙', desc: '缓存、并发、日志与账号' }
  ];

  const state = {
    user: null,
    page: null,
    instance: null,
    sseState: 'offline',
    eventSource: null
  };

  window.Flux = {
    state: state,
    routes: routes,
    navigate: function (id) { location.hash = '#/' + id; },
    refresh: function () { route(true); }
  };

  function boot() {
    document.getElementById('app').innerHTML = '<div class="login-screen"><div class="topcoat-spinner"></div></div>';
    window.addEventListener('hashchange', function () { route(); });
    window.addEventListener('flux:unauthorized', function () {
      state.user = null;
      showLogin('登录已过期，请重新登录');
    });
    api.get('/api/auth/me', { cacheTtl: 0 }).then(function (user) {
      state.user = user;
      renderShell();
      route();
    }).catch(function () {
      showLogin();
    });
  }

  function showLogin(message) {
    if (state.instance && state.instance.destroy) {
      try { state.instance.destroy(); } catch (err) { /* ignore */ }
    }
    state.instance = null;
    state.page = null;
    if (state.eventSource) { state.eventSource.close(); state.eventSource = null; }
    const app = document.getElementById('app');
    app.innerHTML = '';
    const error = h('div', { class: 'login-error', text: message || '' });
    const username = h('input', { class: 'topcoat-text-input', value: 'admin', autocomplete: 'username', placeholder: '用户名' });
    const password = h('input', { class: 'topcoat-text-input', type: 'password', autocomplete: 'current-password', placeholder: '密码' });
    const submit = h('button', { class: 'topcoat-button--cta', type: 'submit', text: '登录' });
    const form = h('form', null,
      h('div', { class: 'mb-12' }, h('label', { text: '用户名' }), username),
      h('div', { class: 'mb-8' }, h('label', { text: '密码' }), password),
      error,
      submit
    );
    form.addEventListener('submit', function (event) {
      event.preventDefault();
      submit.disabled = true;
      submit.textContent = '登录中…';
      error.textContent = '';
      api.post('/api/auth/login', { username: username.value.trim(), password: password.value })
        .then(function (data) {
          api.setToken(data.token);
          state.user = { username: data.username, role: 'admin' };
          renderShell();
          route();
          ui.toast('欢迎回来，' + data.username, 'success');
        })
        .catch(function (err) {
          error.textContent = err.message || '登录失败';
          password.focus();
          password.select();
        })
        .finally(function () {
          submit.disabled = false;
          submit.textContent = '登录';
        });
    });
    const card = h('div', { class: 'login-card' },
      h('div', { class: 'login-card__logo', text: 'F' }),
      h('h1', { text: 'FluxDrive' }),
      h('p', { text: '将阿里云盘、115、百度网盘、天翼云盘、WebDAV 与本地目录聚合为一个文件系统。' }),
      form,
      h('div', { class: 'topcoat-hint mt-12', text: '首次登录默认账号 admin，密码 admin；登录后请尽快修改 config.toml 中的 admin.password。' })
    );
    app.appendChild(h('div', { class: 'login-screen' }, card));
    setTimeout(function () { username.focus(); }, 60);
  }

  function renderShell() {
    const app = document.getElementById('app');
    app.innerHTML = '';
    const menuButton = h('button', { class: 'topcoat-icon-button--quiet hamburger', type: 'button', title: '菜单', text: '☰' });
    const header = h('header', { class: 'app-header topcoat-navigation-bar' },
      menuButton,
      h('div', { class: 'app-header__brand' },
        h('span', { class: 'app-header__logo', text: 'F' }),
        h('span', { class: 'topcoat-navigation-bar__title', text: 'FluxDrive' }),
        h('span', { class: 'app-header__sub', text: '多云盘聚合文件系统' })
      ),
      h('div', { class: 'app-header__spacer' }),
      h('div', { class: 'app-header__right' },
        h('span', { class: 'app-header__user', id: 'headerUser', text: state.user ? state.user.username : '' }),
        h('button', { class: 'topcoat-button--quiet', type: 'button', id: 'logoutButton', text: '退出' })
      )
    );
    const nav = h('nav', { class: 'app-nav' });
    routes.forEach(function (item) {
      const link = h('a', { class: 'app-nav__link', href: '#/' + item.id, dataset: { page: item.id } },
        h('span', { class: 'app-nav__icon', text: item.icon }),
        h('span', { text: item.title })
      );
      nav.appendChild(link);
    });
    const footer = h('div', { class: 'app-sidebar__footer' },
      h('div', { id: 'sseState', text: '实时事件：连接中…' }),
      h('div', { text: 'FluxDrive v' + '0.1.0' }),
      h('div', { text: 'FUSE / WebDAV / REST' })
    );
    const sidebar = h('aside', { class: 'app-sidebar', id: 'sidebar' },
      h('div', { class: 'app-sidebar__group' },
        h('div', { class: 'app-sidebar__label', text: '管理' }), nav
      ),
      footer
    );
    const main = h('main', { class: 'app-main' }, h('div', { class: 'page', id: 'page' }));
    app.appendChild(header);
    app.appendChild(sidebar);
    app.appendChild(main);

    menuButton.addEventListener('click', function () { sidebar.classList.toggle('app-sidebar--open'); });
    main.addEventListener('click', function () {
      if (window.innerWidth < 768) sidebar.classList.remove('app-sidebar--open');
    });
    document.getElementById('logoutButton').addEventListener('click', function () {
      api.post('/api/auth/logout', {}).catch(function () {}).finally(function () {
        api.setToken('');
        state.user = null;
        showLogin();
      });
    });
    connectEvents();
  }

  function connectEvents() {
    if (state.eventSource) return;
    const source = api.connectEvents(function (event) {
      window.dispatchEvent(new CustomEvent('flux:file-event', { detail: event }));
      if (state.page === 'dashboard' && state.instance && state.instance.onFileEvent) {
        state.instance.onFileEvent(event);
      }
    }, function (status) {
      state.sseState = status;
      const el = document.getElementById('sseState');
      if (el) el.textContent = status === 'open' ? '实时事件：已连接' : '实时事件：重连中…';
    });
    if (source) state.eventSource = source;
  }

  function route(force) {
    if (!state.user) return;
    const raw = (location.hash || '#/dashboard').replace(/^#\/?/, '');
    const id = raw.split('/')[0] || 'dashboard';
    const item = routes.find(function (r) { return r.id === id; }) || routes[0];
    if (state.page === item.id && !force) return;
    if (state.instance && state.instance.destroy) {
      try { state.instance.destroy(); } catch (err) { console.warn(err); }
    }
    state.instance = null;
    state.page = item.id;
    document.querySelectorAll('.app-nav__link').forEach(function (link) {
      link.classList.toggle('app-nav__link--active', link.dataset.page === item.id);
    });
    document.title = item.title + ' · FluxDrive';
    const page = document.getElementById('page');
    if (!page) return;
    page.innerHTML = '<div class="topcoat-card center"><span class="topcoat-spinner"></span> 加载中…</div>';
    const mod = window.FluxPages && window.FluxPages[item.id];
    if (!mod) {
      page.innerHTML = '<div class="notice notice--error"><span class="notice__icon">!</span><div>页面模块未加载：' + item.id + '</div></div>';
      return;
    }
    try {
      state.instance = mod.render(page, { item: item }) || null;
    } catch (err) {
      console.error(err);
      page.innerHTML = '<div class="notice notice--error"><span class="notice__icon">!</span><div>' + ui.escapeHtml(err.message || '页面加载失败') + '</div></div>';
    }
    if (window.innerWidth < 768) {
      const sidebar = document.getElementById('sidebar');
      if (sidebar) sidebar.classList.remove('app-sidebar--open');
    }
  }

  document.addEventListener('DOMContentLoaded', boot);
})();

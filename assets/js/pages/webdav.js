/* WebDAV 服务页面：状态、独立账号与访问日志。 */
(function () {
  'use strict';
  const api = window.FluxAPI;
  const ui = window.FluxUI;
  const h = ui.h;

  window.FluxPages = window.FluxPages || {};

  window.FluxPages.webdav = {
    render: function (root) {
      root.innerHTML = '' +
        '<div class="page-head">' +
        '  <div><h1>WebDAV</h1><p>面向飞牛远程挂载、播放器与第三方客户端的标准 WebDAV 出口</p></div>' +
        '  <div class="page-actions"><button class="topcoat-button" id="davReload">刷新</button><button class="topcoat-button--cta" id="davAddUser">添加账号</button></div>' +
        '</div>' +
        '<div class="grid grid--2 section">' +
        '  <div class="topcoat-card"><div class="section__head"><h2>服务状态</h2><span id="davBadge"></span></div><div id="davStatus"></div>' +
        '    <div class="mt-16 flex"><button class="topcoat-button" id="davToggle">停用服务</button><button class="topcoat-button" id="davCopy">复制地址</button></div>' +
        '  </div>' +
        '  <div class="topcoat-card"><div class="section__head"><h2>接入说明</h2></div>' +
        '    <div class="notice"><span class="notice__icon">ⓘ</span><div>Windows 资源管理器 → 映射网络驱动器，输入 WebDAV 地址；macOS Finder → 前往 → 连接服务器。支持 Range 断点续传、PROPFIND / PROPPATCH / LOCK / UNLOCK。</div></div>' +
        '    <div class="toggle-row"><div><div class="toggle-row__title">协议能力</div><div class="toggle-row__desc">PROPFIND · MKCOL · GET/HEAD · PUT · DELETE · MOVE · COPY · PROPPATCH · LOCK/UNLOCK</div></div></div>' +
        '    <div class="toggle-row"><div><div class="toggle-row__title">认证方式</div><div class="toggle-row__desc">HTTP Basic Auth；独立账号可限制根目录与只读权限</div></div></div>' +
        '    <div class="toggle-row"><div><div class="toggle-row__title">匿名访问</div><div class="toggle-row__desc">由配置文件 webdav.enable_anonymous 控制，默认关闭</div></div></div>' +
        '  </div>' +
        '</div>' +
        '<div class="section topcoat-card"><div class="section__head"><h2>独立账号</h2><span class="small muted">管理后台账号也可直接用于 WebDAV 登录</span></div><div class="table-wrap"><table class="topcoat-table"><thead><tr><th>用户名</th><th>根目录</th><th>权限</th><th>状态</th><th>创建时间</th><th style="text-align:right">操作</th></tr></thead><tbody id="davUsers"></tbody></table></div></div>' +
        '<div class="section topcoat-card"><div class="section__head"><h2>访问日志</h2><span class="small muted">最近 100 条 WebDAV 与登录审计</span></div><div class="table-wrap"><table class="topcoat-table"><thead><tr><th>时间</th><th>用户</th><th>动作</th><th>详情</th></tr></thead><tbody id="davLogs"></tbody></table></div></div>';

      const statusBox = root.querySelector('#davStatus');
      const badge = root.querySelector('#davBadge');
      const toggleButton = root.querySelector('#davToggle');
      const usersBox = root.querySelector('#davUsers');
      const logsBox = root.querySelector('#davLogs');
      let status = null;
      let users = [];
      let disposed = false;

      async function load() {
        try {
          const [statusData, userData, logData] = await Promise.all([
            api.get('/api/webdav/status', { cacheTtl: 0 }),
            api.get('/api/webdav/users', { cacheTtl: 0 }),
            api.get('/api/webdav/logs?limit=100', { cacheTtl: 0 })
          ]);
          if (disposed) return;
          status = statusData;
          users = userData.items || [];
          renderStatus();
          renderUsers();
          renderLogs(logData.items || []);
        } catch (err) {
          if (!disposed) ui.toast(err.message, 'error');
        }
      }

      function renderStatus() {
        badge.innerHTML = status.enabled ? ui.badge('运行中', 'success') : ui.badge('已停用', 'warning');
        toggleButton.textContent = status.enabled ? '停用服务' : '启用服务';
        statusBox.innerHTML = '' +
          '<div class="toggle-row"><div><div class="toggle-row__title">访问地址</div><div class="toggle-row__desc mono" style="word-break:break-all">' + ui.escapeHtml(status.url || (location.origin + (status.path || '/dav'))) + '</div></div></div>' +
          '<div class="toggle-row"><div><div class="toggle-row__title">服务路径</div><div class="toggle-row__desc mono">' + ui.escapeHtml(status.path || '/dav') + '</div></div></div>' +
          '<div class="toggle-row"><div><div class="toggle-row__title">端口</div><div class="toggle-row__desc">' + ui.escapeHtml(status.port) + '</div></div></div>' +
          '<div class="toggle-row"><div><div class="toggle-row__title">独立账号</div><div class="toggle-row__desc">' + (status.users || 0) + ' 个</div></div></div>' +
          '<div class="toggle-row"><div><div class="toggle-row__title">匿名访问</div><div class="toggle-row__desc">' + (status.anonymous ? '允许' : '不允许') + (status.anonymous ? '（' + (status.anonymous_read_only ? '只读' : '读写') + '）' : '') + '</div></div></div>' +
          '<div class="toggle-row"><div><div class="toggle-row__title">锁超时</div><div class="toggle-row__desc">' + (status.lock_timeout || 0) + ' 秒</div></div></div>';
      }

      function renderUsers() {
        usersBox.innerHTML = users.length ? users.map(function (user) {
          return '<tr><td><strong>' + ui.escapeHtml(user.username) + '</strong></td>' +
            '<td class="mono">' + ui.escapeHtml(user.root_path) + '</td>' +
            '<td>' + (user.read_only ? ui.badge('只读', 'warning') : ui.badge('读写', 'success')) + '</td>' +
            '<td>' + (user.enabled ? ui.badge('启用', 'success') : ui.badge('停用', '')) + '</td>' +
            '<td class="small muted">' + ui.escapeHtml(ui.formatTime(user.created_at)) + '</td>' +
            '<td><div class="table-actions"><button class="topcoat-button topcoat-button--small" data-action="edit" data-id="' + ui.escapeHtml(user.id) + '">编辑</button>' +
            '<button class="topcoat-button topcoat-button--small" data-action="delete" data-id="' + ui.escapeHtml(user.id) + '">删除</button></div></td></tr>';
        }).join('') : '<tr><td colspan="6" class="topcoat-empty">还没有独立账号，可直接使用 admin 登录</td></tr>';
      }

      function renderLogs(items) {
        logsBox.innerHTML = items.length ? items.map(function (item) {
          return '<tr><td class="small muted mono">' + ui.escapeHtml(item.time) + '</td>' +
            '<td>' + ui.escapeHtml(item.actor) + '</td>' +
            '<td class="mono small">' + ui.escapeHtml(item.action) + '</td>' +
            '<td class="small">' + ui.escapeHtml(item.detail || '-') + '</td></tr>';
        }).join('') : '<tr><td colspan="4" class="topcoat-empty">暂无访问日志</td></tr>';
      }

      function openUserEditor(user) {
        const username = h('input', { class: 'topcoat-text-input', value: user ? user.username : '', placeholder: '用户名' });
        const password = h('input', { class: 'topcoat-text-input', type: 'password', placeholder: user ? '留空则不修改' : '密码', autocomplete: 'new-password' });
        const rootPath = h('input', { class: 'topcoat-text-input', value: user ? user.root_path : '/', placeholder: '/' });
        const readOnly = h('input', { type: 'checkbox', checked: user ? !!user.read_only : false });
        const enabled = h('input', { type: 'checkbox', checked: user ? !!user.enabled : true });
        const body = h('div', null,
          h('div', { class: 'topcoat-form-row' },
            h('div', { class: 'topcoat-field' }, h('label', { text: '用户名' }), username),
            h('div', { class: 'topcoat-field' }, h('label', { text: user ? '新密码（可选）' : '密码' }), password)
          ),
          h('div', { class: 'topcoat-form-row' },
            h('div', { class: 'topcoat-field' }, h('label', { text: '根目录' }), rootPath, h('div', { class: 'topcoat-hint', text: '限制该账号只能访问此虚拟路径' }))
          ),
          h('div', { class: 'flex', style: 'gap:24px' },
            h('label', { class: 'topcoat-toggle' }, readOnly, h('span', { class: 'topcoat-toggle__track' }), h('span', { text: '只读' })),
            h('label', { class: 'topcoat-toggle' }, enabled, h('span', { class: 'topcoat-toggle__track' }), h('span', { text: '启用' }))
          )
        );
        const dialog = ui.modal({
          title: user ? '编辑 WebDAV 账号' : '添加 WebDAV 账号',
          body: body,
          actions: [
            { label: '取消' },
            {
              label: '保存', primary: true, onClick: async function () {
                const payload = {
                  username: username.value.trim(),
                  root_path: rootPath.value.trim() || '/',
                  read_only: readOnly.checked,
                  enabled: enabled.checked
                };
                if (!payload.username) { ui.toast('请填写用户名', 'warning'); return; }
                if (!user && !password.value) { ui.toast('请填写密码', 'warning'); return; }
                if (password.value) payload.password = password.value;
                try {
                  if (user) await api.put('/api/webdav/users/' + encodeURIComponent(user.id), payload);
                  else await api.post('/api/webdav/users', payload);
                  ui.toast(user ? '账号已更新' : '账号已创建', 'success');
                  dialog.close();
                  load();
                } catch (err) { ui.toast(err.message, 'error'); }
              }
            }
          ]
        });
      }

      usersBox.addEventListener('click', async function (event) {
        const button = event.target.closest('button[data-action]');
        if (!button) return;
        const user = users.find(function (item) { return item.id === button.dataset.id; });
        if (!user) return;
        if (button.dataset.action === 'edit') openUserEditor(user);
        if (button.dataset.action === 'delete') {
          const yes = await ui.confirm('删除 WebDAV 账号“' + user.username + '”？', { danger: true, confirmText: '删除' });
          if (!yes) return;
          try {
            await api.del('/api/webdav/users/' + encodeURIComponent(user.id));
            ui.toast('账号已删除', 'success');
            load();
          } catch (err) { ui.toast(err.message, 'error'); }
        }
      });

      toggleButton.addEventListener('click', async function () {
        if (!status) return;
        try {
          await api.post('/api/webdav/toggle', { enabled: !status.enabled });
          ui.toast(status.enabled ? 'WebDAV 已停用' : 'WebDAV 已启用', 'success');
          load();
        } catch (err) { ui.toast(err.message, 'error'); }
      });
      root.querySelector('#davCopy').addEventListener('click', function () {
        const url = (status && status.url) || (location.origin + '/dav');
        if (navigator.clipboard) navigator.clipboard.writeText(url).then(function () { ui.toast('地址已复制', 'success'); });
        else ui.toast(url);
      });
      root.querySelector('#davAddUser').addEventListener('click', function () { openUserEditor(null); });
      root.querySelector('#davReload').addEventListener('click', load);
      load();

      return { destroy: function () { disposed = true; } };
    }
  };
})();

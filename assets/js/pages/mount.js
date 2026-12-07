/* 挂载管理页面：FUSE 挂载点、云盘挂载表与 WebDAV 出口。 */
(function () {
  'use strict';
  const api = window.FluxAPI;
  const ui = window.FluxUI;
  const h = ui.h;

  window.FluxPages = window.FluxPages || {};

  window.FluxPages.mount = {
    render: function (root) {
      root.innerHTML = '' +
        '<div class="page-head">' +
        '  <div><h1>挂载管理</h1><p>查看统一命名空间、FUSE 挂载状态与 WebDAV 访问入口</p></div>' +
        '  <div class="page-actions"><button class="topcoat-button" id="mountReload">刷新</button></div>' +
        '</div>' +
        '<div id="mountNotice"></div>' +
        '<div class="grid grid--2 section">' +
        '  <div class="topcoat-card"><div class="section__head"><h2>FUSE 挂载</h2><span id="fuseBadge"></span></div><div id="fuseInfo"></div>' +
        '    <div class="mt-16">' +
        '      <div class="topcoat-form-row">' +
        '        <div class="topcoat-field"><label>挂载点</label><input class="topcoat-text-input" id="fusePath" placeholder="/CloudNAS"></div>' +
        '        <div class="topcoat-field"><label>选项</label><div class="flex" style="height:34px"><label class="topcoat-toggle"><input type="checkbox" id="fuseAllowOther"><span class="topcoat-toggle__track"></span><span>允许其他用户访问</span></label></div></div>' +
        '      </div>' +
        '      <label class="topcoat-toggle mb-16"><input type="checkbox" id="fuseReadOnly"><span class="topcoat-toggle__track"></span><span>只读挂载</span></label>' +
        '      <div class="flex"><button class="topcoat-button--cta" id="fuseStart">开始挂载</button><button class="topcoat-button" id="fuseStop">卸载</button></div>' +
        '    </div>' +
        '  </div>' +
        '  <div class="topcoat-card"><div class="section__head"><h2>WebDAV 出口</h2><a class="small" href="#/setting">用户设置</a></div><div id="webdavInfo"></div>' +
        '    <div class="notice mt-16"><span class="notice__icon">ⓘ</span><div>Windows 资源管理器：映射网络驱动器，地址填写下方 WebDAV URL。首次连接输入管理后台账号或 WebDAV 独立账号。</div></div>' +
        '  </div>' +
        '</div>' +
        '<div class="section topcoat-card"><div class="section__head"><h2>云盘挂载点</h2><a class="small" href="#/storage">管理云盘</a></div><div class="table-wrap"><table class="topcoat-table"><thead><tr><th>云盘</th><th>类型</th><th>挂载点</th><th>状态</th><th>错误</th></tr></thead><tbody id="mountRows"></tbody></table></div></div>';

      const fuseBadge = root.querySelector('#fuseBadge');
      const fuseInfo = root.querySelector('#fuseInfo');
      const fusePath = root.querySelector('#fusePath');
      const fuseAllowOther = root.querySelector('#fuseAllowOther');
      const fuseReadOnly = root.querySelector('#fuseReadOnly');
      const fuseStart = root.querySelector('#fuseStart');
      const fuseStop = root.querySelector('#fuseStop');
      const webdavInfo = root.querySelector('#webdavInfo');
      const mountRows = root.querySelector('#mountRows');
      const notice = root.querySelector('#mountNotice');
      let disposed = false;

      async function load() {
        try {
          const [data, webdav] = await Promise.all([
            api.get('/api/mounts', { cacheTtl: 0 }),
            api.get('/api/webdav/status', { cacheTtl: 0 }).catch(function () { return null; })
          ]);
          if (disposed) return;
          const supported = !!data.fuse_supported;
          const available = !!data.fuse_available;
          const mounted = !!data.mounted;
          const configured = !!data.configured;
          const fuseReason = data.fuse_reason || data.last_error || '';
          const fuseWarning = data.warning || '';
          fuseBadge.innerHTML = !supported ? ui.badge('当前平台不支持', 'warning') : (!available ? ui.badge('运行环境不可用', 'warning') : ui.badge(mounted ? (fuseWarning ? '已挂载（仅服务用户）' : '已挂载') : '未挂载', mounted ? (fuseWarning ? 'warning' : 'success') : 'warning'));
          fusePath.value = configured ? (data.mount_point || '') : '';
          fuseAllowOther.checked = !!data.allow_other;
          fuseReadOnly.checked = !!data.read_only;
          fuseStart.disabled = !available || mounted || !configured;
          fuseStop.disabled = !supported || !mounted;
          let noticeHtml = '';
          if (!configured) {
            noticeHtml += '<div class="notice notice--warning"><span class="notice__icon">!</span><div><strong>默认挂载点尚未配置。</strong>请先完成配置，FUSE 会自动使用该路径；' +
              '<button class="topcoat-button topcoat-button--small" id="setupMountButton" type="button" style="margin-left:8px">立即配置</button></div></div>';
          }
          if (!supported) {
            noticeHtml += '<div class="notice notice--warning mt-8"><span class="notice__icon">!</span><div><strong>当前操作系统不支持 FUSE。</strong>Windows 请通过 WebDAV 挂载（资源管理器 → 映射网络驱动器），Linux/macOS 可使用 FUSE。</div></div>';
          } else if (!available) {
            noticeHtml += '<div class="notice notice--warning mt-8"><span class="notice__icon">!</span><div><strong>当前运行环境无法进行 FUSE 挂载。</strong>' + ui.escapeHtml(fuseReason || '缺少 /dev/fuse 或 fusermount。') + '<br>可在 fnOS 中确认应用是否获得 FUSE 设备权限；临时可通过下方 WebDAV 地址访问云盘文件。</div></div>';
          } else if (fuseWarning) {
            noticeHtml += '<div class="notice notice--warning mt-8"><span class="notice__icon">!</span><div><strong>已挂载，但其它用户可能看不到。</strong>' + ui.escapeHtml(fuseWarning) + '</div></div>';
          }
          notice.innerHTML = noticeHtml;
          const setupButton = root.querySelector('#setupMountButton');
          if (setupButton) {
            setupButton.addEventListener('click', function () {
              window.Flux.openMountSetup().then(function (ok) { if (ok) load(); });
            });
          }
          fuseInfo.innerHTML = '' +
            '<div class="toggle-row"><div><div class="toggle-row__title">当前状态</div><div class="toggle-row__desc">' + (mounted ? '已挂载到 ' + ui.escapeHtml(data.active_mount) : '未挂载') + '</div></div>' + ui.statusBadge(mounted ? 'mounted' : 'disabled') + '</div>' +
            '<div class="toggle-row"><div><div class="toggle-row__title">默认挂载点</div><div class="toggle-row__desc mono">' + ui.escapeHtml(data.mount_point || '-') + '</div></div>' + (configured ? ui.badge('已配置', 'success') : ui.badge('未配置', 'warning')) + '</div>' +
            '<div class="toggle-row"><div><div class="toggle-row__title">自动挂载</div><div class="toggle-row__desc">' + (data.auto_mount ? '已开启' : '未开启') + '</div></div></div>' +
            '<div class="toggle-row"><div><div class="toggle-row__title">只读模式</div><div class="toggle-row__desc">' + (data.read_only ? '是' : '否') + '</div></div></div>' +
            (fuseReason ? '<div class="notice notice--warning mt-8"><span class="notice__icon">!</span><div>' + ui.escapeHtml(fuseReason) + '</div></div>' : '');
          if (webdav) {
            webdavInfo.innerHTML = '' +
              '<div class="toggle-row"><div><div class="toggle-row__title">状态</div><div class="toggle-row__desc">' + (webdav.enabled ? '已启用' : '已停用') + '</div></div>' + ui.statusBadge(webdav.enabled ? 'enabled' : 'disabled') + '</div>' +
              '<div class="toggle-row"><div><div class="toggle-row__title">访问地址</div><div class="toggle-row__desc mono">' + ui.escapeHtml(webdav.url || (location.origin + (webdav.path || '/dav'))) + '</div></div><button class="topcoat-button topcoat-button--small" id="copyDav">复制</button></div>' +
              '<div class="toggle-row"><div><div class="toggle-row__title">独立账号</div><div class="toggle-row__desc">' + (webdav.users || 0) + ' 个</div></div></div>' +
              '<div class="toggle-row"><div><div class="toggle-row__title">匿名访问</div><div class="toggle-row__desc">' + (webdav.anonymous ? '允许' : '不允许') + '</div></div></div>';
            const copyButton = root.querySelector('#copyDav');
            if (copyButton) {
              copyButton.addEventListener('click', function () {
                const url = webdav.url || (location.origin + (webdav.path || '/dav'));
                if (navigator.clipboard) navigator.clipboard.writeText(url).then(function () { ui.toast('地址已复制', 'success'); });
                else ui.toast(url);
              });
            }
          } else {
            webdavInfo.innerHTML = '<div class="topcoat-empty">WebDAV 状态不可用</div>';
          }
          const storages = data.storages || [];
          mountRows.innerHTML = storages.length ? storages.map(function (item) {
            return '<tr><td><strong>' + ui.escapeHtml(item.name) + '</strong></td>' +
              '<td class="mono">' + ui.escapeHtml(item.provider) + '</td>' +
              '<td class="mono">' + ui.escapeHtml(item.mount_path) +
              '<div class="small muted mt-8">根目录 ' + ui.escapeHtml(item.root_path || '/') + ' · 缓存 ' + (item.cache_enabled ? '开' : '关') + ' · 加密 ' + (item.encrypt_enabled ? '开' : '关') + '</div></td>' +
              '<td>' + ui.statusBadge(item.status) + '</td>' +
              '<td class="small">' + (item.last_error ? '<span class="topcoat-error">' + ui.escapeHtml(item.last_error) + '</span>' : '<span class="muted">-</span>') + '</td></tr>';
          }).join('') : '<tr><td colspan="5" class="topcoat-empty">还没有云盘挂载点</td></tr>';
        } catch (err) {
          if (!disposed) notice.innerHTML = '<div class="notice notice--error"><span class="notice__icon">!</span><div>' + ui.escapeHtml(err.message) + '</div></div>';
        }
      }

      fuseStart.addEventListener('click', async function () {
        if (window.Flux.state.setupStatus && window.Flux.state.setupStatus.mount_configured === false) {
          const ok = await window.Flux.openMountSetup();
          if (ok) load();
          return;
        }
        fuseStart.disabled = true;
        try {
          const result = await api.post('/api/mounts/fuse', {
            path: fusePath.value.trim() || undefined,
            allow_other: fuseAllowOther.checked,
            read_only: fuseReadOnly.checked
          });
          ui.toast(result.message || '挂载成功', 'success');
          fusePath.value = result.path || fusePath.value;
          load();
        } catch (err) {
          ui.toast(err.message, 'error');
        } finally {
          fuseStart.disabled = false;
        }
      });
      fuseStop.addEventListener('click', async function () {
        const yes = await ui.confirm('确定卸载 FUSE 挂载点？正在使用该目录的程序可能会报错。', { danger: true, confirmText: '卸载' });
        if (!yes) return;
        try {
          await api.del('/api/mounts/fuse');
          ui.toast('已卸载', 'success');
          load();
        } catch (err) { ui.toast(err.message, 'error'); }
      });
      root.querySelector('#mountReload').addEventListener('click', load);
      load();

      return { destroy: function () { disposed = true; } };
    }
  };
})();

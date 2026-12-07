/* 云盘管理页面：接入、编辑、启停、刷新与文件浏览。 */
(function () {
  'use strict';
  const api = window.FluxAPI;
  const ui = window.FluxUI;
  const h = ui.h;

  let providersPromise = null;
  let providersCache = [];
  const MASK = '••••••';

  function loadProviders() {
    if (!providersPromise) {
      providersPromise = api.get('/api/storages/providers', { cacheTtl: 60000 }).then(function (data) {
        providersCache = (data && data.providers) || [];
        return providersCache;
      }).catch(function (err) {
        providersPromise = null;
        throw err;
      });
    }
    return providersPromise;
  }

  function providerInfo(id) {
    return providersCache.find(function (p) { return p.id === id; }) || { label: id, fields: [], description: '' };
  }

  function render(root) {
    root.innerHTML = '' +
      '<div class="page-head">' +
      '  <div><h1>云盘管理</h1><p>接入阿里云盘、115、百度网盘、天翼云盘、WebDAV 或本地目录</p></div>' +
      '  <div class="page-actions"><button class="topcoat-button" id="storageReload">刷新</button><button class="topcoat-button" id="storageImportFn">从飞牛导入</button><button class="topcoat-button--cta" id="storageAdd">添加云盘</button></div>' +
      '</div>' +
      '<div id="storageNotice"></div>' +
      '<div class="table-wrap"><table class="topcoat-table">' +
      '<thead><tr><th>名称 / 状态</th><th>类型</th><th>挂载点</th><th>容量</th><th style="text-align:right">操作</th></tr></thead>' +
      '<tbody id="storageRows"><tr><td colspan="5" class="topcoat-empty"><span class="topcoat-spinner"></span> 加载中…</td></tr></tbody>' +
      '</table></div>' +
      '<div class="notice mt-16"><span class="notice__icon">ⓘ</span><div>每条云盘记录是一个独立挂载路径：挂载路径是 VFS 虚拟路径，FUSE 挂载后会出现在默认挂载点下；根目录决定只暴露云盘内的哪个文件夹。Windows 建议通过 WebDAV 访问，Linux/macOS 可使用 FUSE。</div></div>';

    const rows = root.querySelector('#storageRows');
    const notice = root.querySelector('#storageNotice');
    let records = [];
    let disposed = false;

    async function load() {
      try {
        const [list] = await Promise.all([api.get('/api/storages', { cacheTtl: 0 }), loadProviders()]);
        if (disposed) return;
        records = (list && list.items) || [];
        renderRows();
      } catch (err) {
        if (!disposed) rows.innerHTML = '<tr><td colspan="5" class="topcoat-empty">' + ui.escapeHtml(err.message) + '</td></tr>';
      }
    }

    function renderRows() {
      if (!records.length) {
        rows.innerHTML = '<tr><td colspan="5"><div class="empty-state"><div class="empty-state__icon">☁</div><div>还没有接入云盘</div><div class="small mt-8">点击右上角“添加云盘”开始</div></div></td></tr>';
        return;
      }
      rows.innerHTML = records.map(function (record) {
        const info = providerInfo(record.provider);
        const quota = record.quota;
        const quotaText = quota ? ui.formatBytes(quota.used) + ' / ' + ui.formatBytes(quota.total) : '<span class="muted">未获取</span>';
        const usage = quota ? quota.usage : 0;
        const quotaBar = quota ? '<div class="mt-8">' + ui.progress(usage, usage > 90 ? 'danger' : usage > 75 ? 'warning' : 'success') + '</div><div class="small muted mt-8">' + usage.toFixed(1) + '%</div>' : '';
        const status = record.enabled ? '<span class="status-dot status-dot--ok"></span>已启用' : '<span class="status-dot"></span>已停用';
        return '<tr data-id="' + ui.escapeHtml(record.id) + '">' +
          '<td><div class="flex"><strong>' + ui.escapeHtml(record.name) + '</strong>' + (record.last_error ? '<span class="topcoat-badge topcoat-badge--error">异常</span>' : '') + '</div>' +
          '<div class="small muted mt-8">' + status + '</div>' +
          (record.last_error ? '<div class="topcoat-error" title="' + ui.escapeHtml(record.last_error) + '">' + ui.escapeHtml(record.last_error) + '</div>' : '') + '</td>' +
          '<td><div>' + ui.escapeHtml(info.label || record.provider) + '</div><div class="small muted mono">' + ui.escapeHtml(record.provider) + '</div></td>' +
          '<td class="mono">' + ui.escapeHtml(record.mount_path) +
          '<div class="small muted mt-8">根目录 ' + ui.escapeHtml(record.root_path || '/') + '</div>' +
          '<div class="small mt-8">' + (record.cache_enabled ? ui.badge('缓存', 'success') : ui.badge('缓存关闭', 'warning')) + ' ' + (record.encrypt_enabled ? ui.badge('加密', 'success') : ui.badge('明文', '')) + '</div></td>' +
          '<td class="quota-cell">' + quotaText + quotaBar + '</td>' +
          '<td><div class="table-actions">' +
          '<button class="topcoat-button topcoat-button--small" data-action="browse" data-id="' + ui.escapeHtml(record.id) + '">浏览</button>' +
          '<button class="topcoat-button topcoat-button--small" data-action="refresh" data-id="' + ui.escapeHtml(record.id) + '">刷新</button>' +
          '<button class="topcoat-button topcoat-button--small" data-action="edit" data-id="' + ui.escapeHtml(record.id) + '">编辑</button>' +
          '<button class="topcoat-button topcoat-button--small" data-action="toggle" data-id="' + ui.escapeHtml(record.id) + '">' + (record.enabled ? '停用' : '启用') + '</button>' +
          '<button class="topcoat-button topcoat-button--small" data-action="delete" data-id="' + ui.escapeHtml(record.id) + '">删除</button>' +
          '</div></td></tr>';
      }).join('');
    }

    rows.addEventListener('click', function (event) {
      const button = event.target.closest('button[data-action]');
      if (!button) return;
      const record = records.find(function (r) { return r.id === button.dataset.id; });
      if (!record) return;
      const action = button.dataset.action;
      if (action === 'browse') openBrowser(record.mount_path);
      if (action === 'edit') openEditor(record.id).then(function (changed) { if (changed) load(); });
      if (action === 'toggle') toggle(record);
      if (action === 'refresh') refresh(record);
      if (action === 'delete') remove(record);
    });

    async function toggle(record) {
      try {
        await api.post('/api/storages/' + encodeURIComponent(record.id) + '/toggle', { enabled: !record.enabled });
        ui.toast(record.enabled ? '已停用 ' + record.name : '已启用 ' + record.name, 'success');
        load();
      } catch (err) { ui.toast(err.message, 'error'); }
    }

    async function refresh(record) {
      ui.toast('正在刷新 ' + record.name + ' …');
      try {
        await api.post('/api/storages/' + encodeURIComponent(record.id) + '/refresh', {});
        ui.toast(record.name + ' 已刷新', 'success');
        load();
      } catch (err) { ui.toast(err.message, 'error'); }
    }

    async function remove(record) {
      const yes = await ui.confirm('删除云盘“' + record.name + '”后，其挂载点会从虚拟文件系统中移除（云端文件不会被删除）。确定继续？', { danger: true, confirmText: '删除' });
      if (!yes) return;
      try {
        await api.del('/api/storages/' + encodeURIComponent(record.id));
        ui.toast('已删除 ' + record.name, 'success');
        load();
      } catch (err) { ui.toast(err.message, 'error'); }
    }

    async function openFnImport() {
      let data;
      try {
        data = await api.get('/api/storages/fnos/mounts', { cacheTtl: 0 });
      } catch (err) {
        ui.toast(err.message, 'error');
        return;
      }
      const items = (data && data.items) || [];
      const list = h('div', { class: 'mt-8' });
      const selected = new Set();
      items.forEach(function (item) {
        const checkbox = h('input', {
          type: 'checkbox',
          checked: !item.already_imported,
          disabled: !!item.already_imported
        });
        checkbox.addEventListener('change', function () {
          if (checkbox.checked) selected.add(item.path);
          else selected.delete(item.path);
        });
        if (!item.already_imported) selected.add(item.path);
        const kindLabel = {
          aliyun: '阿里云盘',
          baidu: '百度网盘',
          pan115: '115 网盘',
          quark: '夸克网盘',
          clouddrive: 'CloudDrive',
          network: '网络挂载',
          fuse: 'FUSE 挂载',
          remote: '远程挂载'
        }[item.kind] || item.kind || '挂载目录';
        const row = h('label', {
          class: 'notice mt-8',
          style: 'display:flex;gap:10px;align-items:flex-start;cursor:' + (item.already_imported ? 'default' : 'pointer')
        },
          checkbox,
          h('div', null,
            h('strong', { text: item.name || item.path }),
            h('div', { class: 'small muted mt-8', text: kindLabel + ' · ' + item.fs_type + (item.read_only ? ' · 只读' : '') }),
            h('div', { class: 'small mono mt-8', text: item.path }),
            item.already_imported ? h('div', { class: 'small muted mt-8', text: '已导入，无需重复添加' }) : null
          )
        );
        list.appendChild(row);
      });

      const body = h('div', null,
        h('p', { class: 'small muted', text: '飞牛里已经挂载好的网盘/远程目录，可以直接按本地目录接入 FluxDrive，不需要再次登录网盘。凭证仍由飞牛管理。' }),
        data && data.supported === false ? h('div', { class: 'notice notice--warning' }, h('div', { text: (data && data.message) || '当前环境不支持扫描挂载' })) : null,
        items.length ? list : h('div', { class: 'empty-state' }, h('div', { text: '没有发现可导入的云盘挂载' }), h('div', { class: 'small mt-8', text: '请先在飞牛“文件管理 → 远程挂载”中挂载网盘，然后刷新重试。' }))
      );
      const status = h('div', { class: 'small muted mt-12' });
      body.appendChild(status);
      const dialog = ui.modal({
        title: '从飞牛导入已挂载云盘',
        body: body,
        wide: true,
        actions: [
          { label: '取消' },
          {
            label: '导入选中',
            primary: true,
            onClick: async function () {
              const paths = items.filter(function (item) { return selected.has(item.path); });
              if (!paths.length) {
                ui.toast('请先选择要导入的挂载目录', 'warning');
                return;
              }
              let okCount = 0;
              for (const item of paths) {
                status.textContent = '正在导入 ' + (item.name || item.path) + ' …';
                try {
                  await api.post('/api/storages', {
                    name: item.name || '飞牛挂载',
                    provider: 'local',
                    config: { path: item.path, read_only: !!item.read_only },
                    cache_enabled: false,
                    encrypt_enabled: false
                  });
                  okCount += 1;
                } catch (err) {
                  status.textContent = '导入 ' + (item.name || item.path) + ' 失败：' + err.message;
                  status.style.color = '#ee1111';
                  return;
                }
              }
              dialog.close();
              ui.toast('已导入 ' + okCount + ' 个飞牛挂载目录', 'success');
              load();
            }
          }
        ]
      });
    }


    root.querySelector('#storageAdd').addEventListener('click', async function () {
      const ready = await window.Flux.ensureMountConfigured();
      if (!ready) return;
      openEditor(null).then(function (changed) { if (changed) load(); });
    });
    root.querySelector('#storageImportFn').addEventListener('click', openFnImport);
    root.querySelector('#storageReload').addEventListener('click', load);
    load();

    return {
      destroy: function () { disposed = true; }
    };
  }

  async function openEditor(id) {
    let detail = null;
    try {
      await loadProviders();
      if (id) detail = await api.get('/api/storages/' + encodeURIComponent(id), { cacheTtl: 0 });
    } catch (err) {
      ui.toast(err.message, 'error');
      return false;
    }
    const record = detail ? detail.storage : null;
    const initialConfig = (detail && detail.config) || {};
    let currentProvider = record ? record.provider : (providersCache[0] ? providersCache[0].id : '');
    let savedConfig = Object.assign({}, initialConfig);
    let authTokens = {};
    let changed = false;
    let authSaveInFlight = false;

    const nameInput = h('input', { class: 'topcoat-text-input', value: record ? record.name : '', placeholder: '例如：我的阿里云盘' });
    const providerSelect = h('select', { class: 'topcoat-select' });
    providersCache.forEach(function (provider) {
      providerSelect.appendChild(h('option', { value: provider.id, text: provider.label + ' · ' + provider.id, selected: provider.id === currentProvider }));
    });
    const mountInput = h('input', { class: 'topcoat-text-input', value: record ? record.mount_path : '', placeholder: '/my-drive（留空自动生成）' });
    const rootInput = h('input', { class: 'topcoat-text-input', value: record ? (record.root_path || '/') : '/', placeholder: '/ 或 /电影/收藏' });
    const cacheInput = h('input', { type: 'checkbox', checked: record ? !!record.cache_enabled : true });
    const encryptInput = h('input', { type: 'checkbox', checked: record ? !!record.encrypt_enabled : (window.Flux.state.setupStatus ? window.Flux.state.setupStatus.encryption_enabled !== false : true) });
    const enabledInput = h('input', { type: 'checkbox', checked: record ? record.enabled : true });
    const fieldsBox = h('div', { class: 'settings-grid' });
    const authBox = h('div', { class: 'mt-12' });
    const desc = h('div', { class: 'topcoat-hint' });
    const testResult = h('div', { class: 'small mt-8' });
    const encryptWarning = h('div', { class: 'notice notice--warning mt-8 hidden' },
      h('span', { class: 'notice__icon', text: '!' }),
      h('div', { text: '关闭加密后，新写入该挂载点的文件名和内容将以明文保存；已加密数据仍会用当前密钥读取，但不会自动解密迁移。' })
    );

    const body = h('div', null,
      h('div', { class: 'topcoat-form-row' },
        h('div', { class: 'topcoat-field' }, h('label', { text: '名称' }), nameInput),
        h('div', { class: 'topcoat-field' }, h('label', { text: '类型' }), providerSelect)
      ),
      h('div', { class: 'topcoat-form-row' },
        h('div', { class: 'topcoat-field' }, h('label', { text: '挂载路径' }), mountInput,
          h('div', { class: 'topcoat-hint', text: '留空时按网盘名称拼音生成，如「阿里云盘」→ /aliyunpan；重名自动追加 -2、-3' })),
        h('div', { class: 'topcoat-field' }, h('label', { text: '状态' }),
          h('label', { class: 'topcoat-toggle' }, enabledInput, h('span', { class: 'topcoat-toggle__track' }), h('span', { text: '启用' }))
        )
      ),
      h('div', { class: 'topcoat-form-row' },
        h('div', { class: 'topcoat-field' }, h('label', { text: '云盘内根目录' }), rootInput,
          h('div', { class: 'topcoat-hint', text: '只挂载该云盘文件夹；选择后保存时会解析为云盘 file_id' })),
        h('div', { class: 'topcoat-field' }, h('label', { text: '目录浏览' }),
          h('button', { class: 'topcoat-button', type: 'button', id: 'storageChooseFolder', text: '选择云盘文件夹' })
        )
      ),
      h('div', { class: 'topcoat-form-row' },
        h('div', { class: 'topcoat-field' }, h('label', { text: '缓存' }),
          h('label', { class: 'topcoat-toggle' }, cacheInput, h('span', { class: 'topcoat-toggle__track' }), h('span', { text: '启用元数据缓存' }))),
        h('div', { class: 'topcoat-field' }, h('label', { text: '加密' }),
          h('label', { class: 'topcoat-toggle' }, encryptInput, h('span', { class: 'topcoat-toggle__track' }), h('span', { text: '文件名/内容加密' })))
      ),
      encryptWarning,
      h('hr', { class: 'topcoat-divider' }),
      h('div', { class: 'flex mb-8' }, h('strong', { text: '连接配置' }), desc),
      fieldsBox,
      authBox,
      testResult
    );

    function renderFields() {
      const info = providerInfo(currentProvider);
      desc.textContent = info.description || '';
      fieldsBox.innerHTML = '';
      authBox.innerHTML = '';
      (info.fields || []).forEach(function (field) {
        let value = savedConfig[field.name];
        if (value === undefined && field.default !== undefined) value = field.default;
        let input;
        if (field.kind === 'bool') {
          input = h('input', { type: 'checkbox', checked: value === true || value === 'true' || value === 1 });
        } else {
          input = h('input', {
            class: 'topcoat-text-input',
            type: field.kind === 'password' ? 'password' : field.kind === 'number' ? 'number' : 'text',
            value: value === undefined || value === null ? '' : String(value),
            placeholder: field.placeholder || '',
            autocomplete: field.kind === 'password' ? 'new-password' : 'off'
          });
        }
        input.dataset.field = field.name;
        input.dataset.kind = field.kind || 'text';
        const fieldEl = h('div', { class: 'topcoat-field' },
          h('label', null, field.label || field.name, field.required ? h('span', { style: 'color:#ee1111', text: ' *' }) : null),
          field.kind === 'bool'
            ? h('label', { class: 'topcoat-toggle' }, input, h('span', { class: 'topcoat-toggle__track' }), h('span', { text: '启用' }))
            : input,
          field.placeholder && field.kind !== 'bool' ? h('div', { class: 'topcoat-hint', text: field.placeholder }) : null
        );
        fieldsBox.appendChild(fieldEl);
      });
      if (!(info.fields || []).length) fieldsBox.appendChild(h('div', { class: 'topcoat-empty', text: '该类型无需额外配置' }));
      if (currentProvider === 'pan115') {
        const authButton = h('button', { class: 'topcoat-button--cta', type: 'button', text: '账号/短信登录' });
        authButton.addEventListener('click', function () { startWebAuth(); });
        const qrButton = h('button', { class: 'topcoat-button', type: 'button', text: '使用 115 App 扫码' });
        qrButton.addEventListener('click', startPan115Auth);
        authBox.appendChild(h('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap' }, authButton, qrButton));
        authBox.appendChild(h('div', { class: 'topcoat-hint mt-8', text: '账号/短信登录使用 115 官方授权页；扫码使用 115 App 确认。两种方式都会自动回写凭证，无需填写 AppID。' }));
      }
      if (currentProvider === 'aliyundrive_open' || currentProvider === 'baidupan') {
        const authButton = h('button', { class: 'topcoat-button--cta', type: 'button', text: '授权登录' });
        authButton.addEventListener('click', function () { startWebAuth(); });
        authBox.appendChild(h('div', { class: 'flex' },
          authButton,
          h('span', { class: 'topcoat-hint', text: currentProvider === 'aliyundrive_open'
            ? '点击后在应用内官方登录页使用扫码、短信验证码或账号密码登录，凭证会自动写回。无需登记开放平台应用。'
            : '扫码，或在下方百度官方页面用账号密码/短信验证码登录；凭证会自动写回。无需登记开放平台应用。' })
        ));
        if (currentProvider === 'aliyundrive_open') {
          authBox.appendChild(h('div', { class: 'topcoat-hint mt-8', text: '登录在阿里云盘官方页面完成（扫码/短信/账号密码均可）；令牌刷新由 OpenList 社区在线 API 协助，可用 FLUXDRIVE_ALIYUN_TOKEN_PROXY 替换为自建服务。' }));
        }
      }
    }

    function needsAuthorization(provider) {
      return provider === 'aliyundrive_open' || provider === 'baidupan' || provider === 'pan115';
    }

    function hasAuthorizationToken() {
      return !!(authTokens.access_token || authTokens.refresh_token ||
        savedConfig.access_token || savedConfig.refresh_token);
    }

    async function saveStorage(autoSave) {
      const name = nameInput.value.trim();
      if (!name) {
        ui.toast('请填写云盘名称', 'warning');
        nameInput.focus();
        return { ok: false, error: '请填写云盘名称' };
      }
      if (!currentProvider) {
        ui.toast('请选择云盘类型', 'warning');
        return { ok: false, error: '请选择云盘类型' };
      }
      if (!record && needsAuthorization(currentProvider) && !hasAuthorizationToken()) {
        ui.toast('请先点击“授权登录”完成网盘授权', 'warning');
        return { ok: false, error: '尚未取得网盘授权凭证' };
      }
      const info = providerInfo(currentProvider);
      const config = collectConfig();
      const missing = (info.fields || []).filter(function (field) {
        return field.required && !record && (config[field.name] === undefined || config[field.name] === '');
      });
      if (missing.length) {
        const message = '请填写：' + missing.map(function (field) { return field.label; }).join('、');
        ui.toast(message, 'warning');
        return { ok: false, error: message };
      }
      const payload = {
        name: name,
        provider: currentProvider,
        mount_path: mountInput.value.trim(),
        root_path: rootInput.value.trim() || '/',
        cache_enabled: cacheInput.checked,
        encrypt_enabled: encryptInput.checked,
        enabled: enabledInput.checked,
        config: config
      };
      if (authSaveInFlight) return { ok: false, error: '正在保存，请稍候' };
      authSaveInFlight = true;
      try {
        if (record) {
          await api.put('/api/storages/' + encodeURIComponent(record.id), payload);
          ui.toast('云盘已更新', 'success');
        } else {
          await api.post('/api/storages', payload);
          ui.toast('云盘已接入', 'success');
        }
        changed = true;
        if (!autoSave) dialog.close();
        return { ok: true };
      } catch (err) {
        const message = err && err.message ? err.message : '保存失败';
        ui.toast(message, 'error');
        return { ok: false, error: message };
      } finally {
        authSaveInFlight = false;
      }
    }

    encryptInput.addEventListener('change', async function () {
      const was = record ? !!record.encrypt_enabled : true;
      if (!encryptInput.checked && was) {
        const yes = await ui.confirm('关闭加密后，新写入该挂载点的文件名与内容将以明文保存；已有加密数据仍需原密钥读取。确定关闭？', {
          danger: true,
          title: '关闭文件名/内容加密',
          confirmText: '仍然关闭'
        });
        if (!yes) {
          encryptInput.checked = true;
          return;
        }
      } else if (encryptInput.checked && record && !record.encrypt_enabled) {
        const yes = await ui.confirm('该云盘此前以明文保存。现在开启加密后，云端已有的明文文件不会自动加密，且可能无法在加密视图中显示。建议新建云盘时启用加密。确定继续？', {
          danger: true,
          title: '对已有云盘开启加密',
          confirmText: '仍然开启'
        });
        if (!yes) {
          encryptInput.checked = false;
          return;
        }
      }
      encryptWarning.classList.toggle('hidden', encryptInput.checked);
    });
    encryptWarning.classList.toggle('hidden', encryptInput.checked);

    function collectConfig() {
      const config = {};
      fieldsBox.querySelectorAll('[data-field]').forEach(function (input) {
        const kind = input.dataset.kind;
        if (kind === 'bool') config[input.dataset.field] = input.checked;
        else {
          const value = input.value.trim();
          if (value !== '' && value !== MASK) config[input.dataset.field] = value;
        }
      });
      Object.keys(authTokens).forEach(function (key) {
        if (authTokens[key] !== undefined && authTokens[key] !== null && authTokens[key] !== '') {
          config[key] = authTokens[key];
        }
      });
      return config;
    }

    function setAuthTokens(patch) {
      if (typeof patch === 'string') patch = { access_token: patch };
      (patch && typeof patch === 'object' ? Object.keys(patch) : []).forEach(function (key) {
        if (patch[key] !== undefined && patch[key] !== null) authTokens[key] = patch[key];
      });
    }

    async function startWebAuth(mode) {
      const external = currentProvider === 'pan115';
      // 115 官方授权页会做 frame-busting，无法嵌入 iframe；在用户点击栈里先开窗口。
      const popup = external ? window.open('about:blank', 'fluxdrive-auth-115', 'width=980,height=820') : null;
      if (popup) {
        try {
          popup.document.title = '115 授权';
          popup.document.body.innerHTML = '<p style="font:14px/1.6 sans-serif;padding:24px;color:#475467">正在打开 115 官方授权页…</p>';
        } catch (_) {}
      }
      let start;
      try {
        start = await api.post('/api/storages/oauth/start', {
          provider: currentProvider,
          storage_id: record ? record.id : undefined,
          mode: mode === 'qrcode' ? 'qrcode' : undefined
        });
      } catch (err) {
        if (popup) popup.close();
        ui.toast(err.message, 'error');
        return;
      }
      if (external && popup && start.auth_url) popup.location.href = start.auth_url;

      if (external) {
        const status = h('div', { class: 'notice mt-8' },
          h('span', { class: 'notice__icon', text: 'ⓘ' }),
          h('div', null,
            h('strong', { text: '115 官方登录窗口已打开' }),
            h('div', { class: 'mt-8', text: '115 官方授权页禁止嵌入 iframe；请在新窗口中使用短信验证码或账号密码登录，完成后会自动回写凭证。' })
          )
        );
        authBox.appendChild(status);
        if (!popup) {
          status.querySelector('div').textContent = '浏览器拦截了 115 登录窗口，请允许弹窗后重新点击“账号/短信登录”。';
        }
        let stopped = false;
        let attempts = 0;
        let timer = null;
        const authChannel = (typeof BroadcastChannel === 'function') ? new BroadcastChannel('fluxdrive-auth') : null;
        const maxAttempts = Math.max(30, Math.ceil((start.expires_in || 600) / Math.max(2, start.poll_interval || 2)));
        function stop() {
          stopped = true;
          if (timer) window.clearInterval(timer);
          timer = null;
          if (authChannel) {
            try { authChannel.close(); } catch (_) {}
          }
          if (popup && !popup.closed) {
            try { popup.close(); } catch (_) {}
          }
        }
        function onExternalAuthEvent(data) {
          if (!data || data.state !== start.state) return;
          if (data.action === 'fluxdrive-auth-error') {
            status.className = 'notice notice--warning mt-8';
            status.querySelector('div').innerHTML = '<strong>115 授权未完成</strong><div class="mt-8">' + ui.escapeHtml(data.message || '官方授权页未完成') + '</div>';
            stop();
            return;
          }
          if (data.action === 'fluxdrive-auth-complete') {
            status.querySelector('div').textContent = '115 已返回授权码，正在换取令牌并保存…';
          }
        }
        if (authChannel) authChannel.onmessage = function (event) { onExternalAuthEvent(event.data); };
        let ticking = false;
        async function tick() {
          if (stopped || ticking) return;
          ticking = true;
          if (!authBox.isConnected) { stop(); return; }
          attempts += 1;
          if (popup && popup.closed && attempts > 2) {
            status.querySelector('div').textContent = '115 官方登录窗口已关闭；如未完成授权，请重新点击“授权登录”。';
            stop();
            return;
          }
          if (attempts > maxAttempts) {
            status.querySelector('div').textContent = '115 授权超时，请重新点击“授权登录”。';
            stop();
            return;
          }
          try {
            const result = await api.get('/api/storages/oauth/result?state=' + encodeURIComponent(start.state), { cacheTtl: 0 });
            if (stopped) return;
            if (result.status === 'ok') {
              stop();
              setAuthTokens(result.config_patch || result.token || {});
              ui.toast('115 网盘授权成功', 'success');
              if (record) {
                changed = true;
                status.className = 'notice notice--success mt-8';
                status.querySelector('div').innerHTML = '<strong>115 授权成功</strong><div class="mt-8">凭证已自动写回。</div>';
              } else if (nameInput.value.trim()) {
                const saveResult = await saveStorage(true);
                if (saveResult.ok) {
                  changed = true;
                  status.className = 'notice notice--success mt-8';
                  status.querySelector('div').innerHTML = '<strong>115 授权成功</strong><div class="mt-8">凭证已自动保存。</div>';
                } else {
                  status.className = 'notice notice--warning mt-8';
                  status.querySelector('div').textContent = '授权成功，但保存失败：' + (saveResult.error || '请检查表单后点击“保存”');
                }
              } else {
                status.className = 'notice notice--warning mt-8';
                status.querySelector('div').textContent = '115 授权成功，请填写云盘名称后点击“保存”。';
              }
              return;
            }
            if (result.status === 'error') {
              status.querySelector('div').textContent = '115 授权失败：' + (result.message || '未知错误');
              stop();
            }
          } catch (err) {
            status.querySelector('div').textContent = '查询 115 授权结果失败：' + err.message;
          } finally {
            ticking = false;
          }
        }
        timer = window.setInterval(tick, Math.max(2, start.poll_interval || 2) * 1000);
        const observer = new MutationObserver(function () {
          if (!authBox.isConnected) {
            stop();
            observer.disconnect();
          }
        });
        observer.observe(document.body, { childList: true });
        tick();
        return;
      }

      const status = h('div', { class: 'small mt-12', style: 'text-align:center;color:#666', text: start.message || '等待授权…' });
      const body = h('div', null,
        h('div', { class: 'notice' },
          h('span', { class: 'notice__icon', text: '🔒' }),
          h('div', null,
            h('strong', { text: '网盘官方授权登录' }),
            h('div', { class: 'mt-8', text: '登录和授权都在网盘官方页面完成，FluxDrive 不会接触你的账号密码；授权成功后凭证会自动写回。' })
          )
        )
      );

      if (start.flow === 'web_login' && currentProvider !== 'pan115') {
        body.appendChild(h('div', { class: 'mt-12', style: 'text-align:center' },
          h('div', { class: 'small muted', text: '阿里云盘官方登录页支持以下方式' }),
          h('div', { class: 'mt-8', style: 'display:flex;gap:8px;justify-content:center;flex-wrap:wrap' },
            h('span', { class: 'topcoat-badge', text: '扫码登录' }),
            h('span', { class: 'topcoat-badge', text: '短信验证码' }),
            h('span', { class: 'topcoat-badge', text: '账号密码' })
          )
        ));
      }

      if (start.qr_svg) {
        const qr = h('div', {
          class: 'auth-qr',
          style: 'width:236px;height:236px;margin:16px auto 14px;padding:8px;background:#fff;border:1px solid #e7e7e7;border-radius:12px;box-sizing:border-box;display:flex;align-items:center;justify-content:center;overflow:hidden'
        });
        qr.innerHTML = start.qr_svg;
        body.appendChild(qr);
        body.appendChild(h('div', { class: 'small muted', style: 'text-align:center;margin-top:2px', text: '请使用对应网盘 App 扫码' }));
      }
      if (start.qr_image_url) {
        body.appendChild(h('div', { class: 'small muted mt-12', style: 'text-align:center', text: '扫码授权' }));
        body.appendChild(h('img', {
          src: start.qr_image_url,
          alt: '授权二维码',
          style: 'width:220px;height:220px;display:block;margin:8px auto;border:1px solid #e7e7e7;border-radius:12px;background:#fff'
        }));
      }
      if (start.user_code) {
        body.appendChild(h('div', { class: 'small muted mt-12', style: 'text-align:center', text: '设备授权码' }));
        body.appendChild(h('div', {
          class: 'mono',
          style: 'text-align:center;font-size:24px;letter-spacing:5px;font-weight:700;margin:6px 0 10px;color:#1f2937',
          text: start.user_code
        }));
      }
      if (start.auth_url && !external) {
        const frame = h('iframe', {
          src: start.auth_url,
          title: currentProvider === 'baidupan' ? '百度网盘官方授权' : '阿里云盘官方登录',
          allow: 'clipboard-read; clipboard-write',
          sandbox: 'allow-scripts allow-same-origin allow-forms allow-popups allow-popups-to-escape-sandbox allow-modals allow-storage-access-by-user-activation',
          style: 'display:block;width:100%;height:' + (start.flow === 'web_login' ? '500px' : '620px') + ';border:0;background:#fff'
        });
        body.appendChild(h('div', { class: 'auth-embed', style: 'margin-top:12px;border:1px solid #e7e7e7;border-radius:10px;overflow:hidden;background:#fff' }, frame));
        body.appendChild(h('div', { class: 'small muted mt-8', style: 'text-align:center', text: start.flow === 'web_login'
          ? (currentProvider === 'pan115'
            ? '在下方 115 官方页面使用短信验证码或账号密码登录，完成后本窗口会自动关闭。'
            : '在下方官方页面选择扫码、短信验证码或账号密码登录，完成后本窗口会自动关闭。')
          : '也可以在上方官方页面使用百度账号密码或短信验证码登录。' }));
      } else if (external && start.auth_url) {
        body.appendChild(h('div', { class: 'notice notice--warning mt-12' },
          h('span', { class: 'notice__icon', text: '!' }),
          h('div', { text: '115 官方授权页禁止嵌入 iframe，已为你打开官方登录窗口；窗口内可用短信验证码或账号密码登录，完成后会自动关闭。' })
        ));
        body.appendChild(h('div', { class: 'mt-12', style: 'text-align:center' },
          h('button', {
            class: 'topcoat-button',
            type: 'button',
            text: '重新打开 115 官方登录窗口',
            onclick: function () { window.open(start.auth_url, 'fluxdrive-auth-115', 'width=980,height=820'); }
          })
        ));
      } else if (start.web_url) {
        body.appendChild(h('div', { class: 'mt-12', style: 'text-align:center' },
          h('a', { href: start.web_url, target: '_blank', rel: 'noopener', text: '打开官方授权页面' })
        ));
      }
      if (start.flow === 'web_login' && currentProvider === 'aliyundrive_open') {
        body.appendChild(h('div', { class: 'mt-12', style: 'text-align:center' },
          h('button', {
            class: 'topcoat-button',
            type: 'button',
            text: '官方页面没有反应？改用应用内扫码',
            onclick: function () {
              stop();
              dialog.close();
              startWebAuth('qrcode');
            }
          })
        ));
        body.appendChild(h('div', { class: 'small muted mt-8', style: 'text-align:center',
          text: '官方登录页受浏览器跨域限制时可能无法回传凭证；备用扫码使用阿里云官方二维码接口，仍在同一个应用弹窗内完成。' }));
      }
      body.appendChild(status);

      const dialog = ui.modal({
        title: currentProvider === 'baidupan'
          ? '百度网盘官方授权'
          : currentProvider === 'pan115'
            ? '115 网盘官方授权'
            : (start.flow === 'web_login' ? '阿里云盘官方登录' : '阿里云盘扫码授权'),
        body: body,
        wide: true,
        actions: [{ label: '取消' }]
      });
      let stopped = false;
      let attempts = 0;
      let timer = null;
      let ticking = false;
      let authMessageHandler = null;
      const maxAttempts = Math.max(30, Math.ceil((start.expires_in || 300) / Math.max(2, start.poll_interval || 2)));
      function stop() {
        stopped = true;
        if (timer) window.clearInterval(timer);
        timer = null;
        if (popup && !popup.closed) {
          try { popup.close(); } catch (_) {}
        }
        if (authMessageHandler) {
          window.removeEventListener('message', authMessageHandler);
          authMessageHandler = null;
        }
      }
      async function onAuthMessage(event) {
        if (event.origin !== window.location.origin) return;
        const data = event.data || {};
        if (data.state !== start.state) return;
        if (data.action === 'fluxdrive-auth-error') {
          status.textContent = '授权失败：' + (data.message || '官方授权页未完成');
          status.style.color = '#ee1111';
          stop();
          return;
        }
        if (data.action !== 'fluxdrive-auth-token' || !data.token) return;
        try {
          await api.post('/api/storages/oauth/complete', { state: start.state, token: data.token });
        } catch (_) {
          // 登录页自己也会调用 complete；这里只是防止它被跳转打断。
        }
      }
      authMessageHandler = onAuthMessage;
      window.addEventListener('message', authMessageHandler);
      async function tick() {
        if (stopped || ticking) return;
        ticking = true;
        attempts += 1;
        if (attempts > maxAttempts) {
          status.textContent = '授权超时，请关闭后重新发起';
          status.style.color = '#ee1111';
          stop();
          return;
        }
        try {
          const result = await api.get('/api/storages/oauth/result?state=' + encodeURIComponent(start.state), { cacheTtl: 0 });
          if (stopped) return;
          if (result.status === 'ok') {
            // 后端另一个轮询可能只返回 status=ok，尚未带凭证；此时继续轮询，
            // 不能拿空 token 去保存，否则会出现“授权成功但保存失败”。
            if (!record && !result.token && !result.config_patch) {
              status.textContent = '授权成功，正在读取凭证…';
              status.style.color = '#2b7fff';
              return;
            }
            stop();
            setAuthTokens(result.config_patch || result.token || {});
            status.textContent = result.saved ? '授权成功，凭证已自动保存。' : '授权成功，正在保存…';
            status.style.color = '#007a00';
            ui.toast('网盘授权成功', 'success');
            if (record || result.saved) {
              changed = true;
              window.setTimeout(function () { dialog.close(); }, 700);
            } else if (nameInput.value.trim()) {
              const saveResult = await saveStorage(true);
              if (saveResult.ok) {
                changed = true;
                window.setTimeout(function () { dialog.close(); }, 500);
              } else {
                status.textContent = '授权成功，但保存失败：' + (saveResult.error || '请检查表单后点击“保存”');
                status.style.color = '#ee1111';
              }
            } else {
              status.textContent = '授权成功，请填写云盘名称后点击“保存”。';
              window.setTimeout(function () { dialog.close(); }, 900);
            }
            return;
          }
          if (result.status === 'error') {
            status.textContent = '授权失败：' + (result.message || '未知错误');
            status.style.color = '#ee1111';
            stop();
            return;
          }
          if (result.status === 'scanned') {
            status.textContent = '已扫码，请在手机上确认登录…';
            status.style.color = '#007a00';
          } else {
            status.textContent = currentProvider === 'baidupan'
              ? '等待你在百度官方页面完成授权…'
              : currentProvider === 'pan115'
                ? '等待你在 115 官方授权页完成登录…'
                : (start.flow === 'web_login' ? '等待你在官方登录页完成登录…' : '等待扫码…');
          }
        } catch (err) {
          status.textContent = '查询授权结果失败：' + err.message;
        } finally {
          ticking = false;
        }
      }
      const observer = new MutationObserver(function () {
        if (!document.body.contains(dialog.backdrop)) {
          stop();
          observer.disconnect();
        }
      });
      observer.observe(document.body, { childList: true });
      timer = window.setInterval(tick, Math.max(2, start.poll_interval || 2) * 1000);
      tick();
    }

    async function chooseCloudFolder() {
      const info = providerInfo(currentProvider);
      if (!info || !info.id) {
        ui.toast('请先选择云盘类型', 'warning');
        return;
      }
      let currentPath = rootInput.value.trim() || '/';
      const pathLabel = h('div', { class: 'mono small mb-8', text: currentPath });
      const list = h('div', { class: 'browser__list' });
      const status = h('div', { class: 'small muted mt-8' });
      const chooseButton = h('button', { class: 'topcoat-button--cta', type: 'button', text: '选择当前文件夹' });
      const upButton = h('button', { class: 'topcoat-button', type: 'button', text: '上一级' });
      const body = h('div', null,
        h('div', { class: 'notice' }, h('span', { class: 'notice__icon', text: 'ⓘ' }), h('div', { text: '浏览的是云盘内置目录。选择后，该挂载路径只会显示此文件夹下的内容。' })),
        h('div', { class: 'flex mt-12 mb-8' }, upButton, chooseButton),
        h('div', { class: 'topcoat-field' }, h('label', { text: '当前路径' }), pathLabel),
        list,
        status
      );
      const dialog = ui.modal({ title: '选择云盘文件夹', body: body, wide: true, footer: false });
      let disposed = false;

      async function load(path) {
        currentPath = path || '/';
        pathLabel.textContent = currentPath;
        list.innerHTML = '<div class="topcoat-empty"><span class="topcoat-spinner"></span> 读取云盘目录…</div>';
        try {
          const result = await api.post('/api/storages/folders', {
            provider: currentProvider,
            storage_id: record ? record.id : undefined,
            config: collectConfig(),
            path: currentPath
          });
          if (disposed) return;
          currentPath = result.path || currentPath;
          pathLabel.textContent = currentPath;
          const entries = result.entries || [];
          list.innerHTML = '';
          if (!entries.length) {
            list.appendChild(h('div', { class: 'topcoat-empty', text: '当前文件夹下没有子文件夹' }));
          } else {
            entries.forEach(function (entry) {
              const row = h('button', { class: 'file-row', type: 'button' });
              row.appendChild(h('div', { class: 'file-row__icon', text: '📁' }));
              row.appendChild(h('div', { class: 'file-row__name', text: entry.name }));
              row.appendChild(h('div', { class: 'file-row__size', text: '进入' }));
              row.addEventListener('click', function () { load(entry.path); });
              list.appendChild(row);
            });
          }
          upButton.disabled = currentPath === '/';
          status.textContent = '共 ' + entries.length + ' 个子文件夹';
        } catch (err) {
          if (!disposed) list.innerHTML = '<div class="topcoat-empty">' + ui.escapeHtml(err.message) + '</div>';
        }
      }

      upButton.addEventListener('click', function () {
        if (currentPath === '/') return;
        const idx = currentPath.replace(/\/+$/, '').lastIndexOf('/');
        load(idx <= 0 ? '/' : currentPath.slice(0, idx));
      });
      chooseButton.addEventListener('click', function () {
        rootInput.value = currentPath || '/';
        dialog.close();
        ui.toast('已选择云盘文件夹：' + rootInput.value, 'success');
      });
      const observer = new MutationObserver(function () {
        if (!document.body.contains(dialog.backdrop)) {
          disposed = true;
          observer.disconnect();
        }
      });
      observer.observe(document.body, { childList: true });
      load(currentPath);
    }

    body.querySelector('#storageChooseFolder').addEventListener('click', chooseCloudFolder);

    async function startPan115Auth() {
      let start;
      try {
        start = await api.post('/api/storages/115/qrcode', {});
      } catch (err) {
        ui.toast(err.message, 'error');
        return;
      }
      const image = h('img', {
        src: start.qrcode_image,
        alt: '115 登录二维码',
        style: 'width:220px;height:220px;display:block;margin:0 auto;border:1px solid #e7e7e7;border-radius:10px;background:#fff'
      });
      const qr = h('div', {
        style: 'width:236px;height:236px;margin:0 auto;padding:8px;background:#fff;border:1px solid #e7e7e7;border-radius:10px;box-sizing:border-box;display:flex;align-items:center;justify-content:center;overflow:hidden'
      });
      if (start.qrcode_svg) qr.innerHTML = start.qrcode_svg;
      else qr.appendChild(image);
      const status = h('div', { class: 'small mt-12', style: 'text-align:center;color:#666', text: '等待扫码…' });
      const hint = h('div', { class: 'topcoat-hint', style: 'text-align:center', text: '请使用 115 App 扫描二维码，并在手机上确认登录' });
      const dialog = ui.modal({
        title: '115 扫码授权',
        body: h('div', null, qr, status, hint),
        actions: [{ label: '关闭' }]
      });
      let stopped = false;
      let attempts = 0;
      let timer = null;
      let ticking = false;
      function stop() {
        stopped = true;
        if (timer) window.clearInterval(timer);
        timer = null;
      }
      async function tick() {
        if (stopped || ticking) return;
        ticking = true;
        attempts += 1;
        if (attempts > 150) {
          status.textContent = '二维码已过期，请关闭后重新发起授权';
          stop();
          return;
        }
        try {
          const result = await api.post('/api/storages/115/qrcode/poll', {
            uid: start.uid,
            time: start.time,
            sign: start.sign,
            code_verifier: start.code_verifier
          });
          if (stopped) return;
          if (result.status === 'authorized') {
            setAuthTokens({
              access_token: result.access_token,
              refresh_token: result.refresh_token
            });
            status.textContent = '授权成功，正在保存…';
            status.style.color = '#007a00';
            stop();
            ui.toast('115 授权成功', 'success');
            if (nameInput.value.trim()) {
              const saveResult = await saveStorage(true);
              if (saveResult.ok) changed = true;
              status.textContent = saveResult.ok ? '授权成功，凭证已自动保存' : ('授权成功，但保存失败：' + (saveResult.error || '请检查表单后点击“保存”'));
            } else {
              status.textContent = '授权成功，请填写云盘名称后点击“保存”';
            }
            window.setTimeout(function () { dialog.close(); }, 700);
            return;
          }
          if (result.status === 'expired') {
            status.textContent = '二维码已过期，请关闭后重新发起授权';
            stop();
            return;
          }
          if (result.status === 'canceled') {
            status.textContent = '已在手机上取消授权';
            stop();
            return;
          }
          status.textContent = result.status === 'scanned' ? '已扫码，请在手机上确认…' : '等待扫码…';
        } catch (err) {
          status.textContent = '状态查询失败：' + err.message;
        } finally {
          ticking = false;
        }
      }
      const observer = new MutationObserver(function () {
        if (!document.body.contains(dialog.backdrop)) {
          stop();
          observer.disconnect();
        }
      });
      observer.observe(document.body, { childList: true });
      timer = window.setInterval(tick, 2000);
      tick();
    }

    providerSelect.addEventListener('change', function () {
      currentProvider = providerSelect.value;
      savedConfig = {};
      authTokens = {};
      renderFields();
    });
    renderFields();

    const dialog = ui.modal({
      title: record ? '编辑云盘 · ' + record.name : '添加云盘',
      body: body,
      wide: true,
      actions: [
        {
          label: '测试连接',
          onClick: async function () {
            if (!record && needsAuthorization(currentProvider) && !hasAuthorizationToken()) {
              ui.toast('请先完成“授权登录”再测试连接', 'warning');
              return;
            }
            const config = collectConfig();
            testResult.textContent = '正在测试连接…';
            testResult.style.color = '#666';
            try {
              const result = await api.post('/api/storages/test', { provider: currentProvider, config: config });
              const quota = result.quota ? '，容量 ' + ui.formatBytes(result.quota.used) + ' / ' + ui.formatBytes(result.quota.total) : '';
              testResult.textContent = '连接成功：' + result.name + quota;
              testResult.style.color = '#007a00';
            } catch (err) {
              testResult.textContent = '连接失败：' + err.message;
              testResult.style.color = '#ee1111';
            }
          }
        },
        { label: '取消' },
        {
          label: '保存',
          primary: true,
          onClick: function () { saveStorage(false); }
        }
      ]
    });
    return new Promise(function (resolve) {
      const observer = new MutationObserver(function () {
        if (!document.body.contains(dialog.backdrop)) {
          observer.disconnect();
          resolve(changed);
        }
      });
      observer.observe(document.body, { childList: true });
    });
  }

  function openBrowser(startPath) {
    let currentPath = startPath || '/';
    let entries = [];
    let disposed = false;
    const breadcrumb = h('div', { class: 'breadcrumb' });
    const list = h('div', { class: 'browser__list' });
    const status = h('span', { class: 'small muted' });
    const uploadInput = h('input', { type: 'file', multiple: true, style: 'display:none' });
    const uploadButton = h('button', { class: 'topcoat-button topcoat-button--small', type: 'button', text: '上传文件' });
    const mkdirButton = h('button', { class: 'topcoat-button topcoat-button--small', type: 'button', text: '新建文件夹' });
    const refreshButton = h('button', { class: 'topcoat-button topcoat-button--small', type: 'button', text: '刷新' });
    const bar = h('div', { class: 'browser__bar' }, breadcrumb, h('div', { class: 'right flex' }, status, uploadButton, mkdirButton, refreshButton, uploadInput));
    const body = h('div', { class: 'browser' }, bar, list);
    const dialog = ui.modal({ title: '文件浏览', body: body, wide: true, footer: false });

    async function load(path) {
      currentPath = path || '/';
      list.innerHTML = '<div class="topcoat-empty"><span class="topcoat-spinner"></span> 加载中…</div>';
      try {
        const data = await api.get('/api/files?path=' + encodeURIComponent(currentPath), { cacheTtl: 0 });
        if (disposed) return;
        currentPath = data.path || currentPath;
        entries = (data.entries || []).slice().sort(function (a, b) {
          if (a.is_dir !== b.is_dir) return a.is_dir ? -1 : 1;
          return String(a.name).localeCompare(String(b.name), 'zh-CN');
        });
        renderBreadcrumb();
        renderEntries();
      } catch (err) {
        list.innerHTML = '<div class="topcoat-empty">' + ui.escapeHtml(err.message) + '</div>';
      }
    }

    function renderBreadcrumb() {
      breadcrumb.innerHTML = '';
      const rootButton = h('button', { class: 'breadcrumb__item', type: 'button', text: '根目录' });
      rootButton.addEventListener('click', function () { load('/'); });
      breadcrumb.appendChild(rootButton);
      let accumulated = '';
      currentPath.split('/').filter(function (part) { return part; }).forEach(function (part) {
        accumulated += '/' + part;
        const target = accumulated;
        breadcrumb.appendChild(h('span', { class: 'breadcrumb__sep', text: '/' }));
        const button = h('button', { class: 'breadcrumb__item', type: 'button', text: part });
        button.addEventListener('click', function () { load(target); });
        breadcrumb.appendChild(button);
      });
    }

    function entryRow(entry) {
      const row = h('div', { class: 'file-row' });
      row.appendChild(h('div', { class: 'file-row__icon', text: entry.is_dir ? '📁' : '📄' }));
      const name = h('div', { class: 'file-row__name', text: entry.name, title: entry.name });
      name.addEventListener('click', function () {
        if (entry.is_dir) load(ui.joinPath(currentPath, entry.name));
      });
      row.appendChild(name);
      row.appendChild(h('div', { class: 'file-row__size', text: entry.is_dir ? '-' : ui.formatBytes(entry.size) }));
      row.appendChild(h('div', { class: 'file-row__time', text: ui.formatTime(entry.modified_at) }));
      const actions = h('div', { class: 'file-row__actions' });
      if (!entry.is_dir) {
        const download = h('button', { class: 'topcoat-button topcoat-button--small', type: 'button', text: '下载' });
        download.addEventListener('click', function () {
          const href = '/api/files/download?path=' + encodeURIComponent(ui.joinPath(currentPath, entry.name));
          const anchor = document.createElement('a');
          anchor.href = href;
          anchor.download = entry.name;
          document.body.appendChild(anchor);
          anchor.click();
          anchor.remove();
        });
        actions.appendChild(download);
      }
      const rename = h('button', { class: 'topcoat-button topcoat-button--small', type: 'button', text: '重命名' });
      rename.addEventListener('click', async function () {
        const newName = await ui.prompt('重命名', '新名称', entry.name);
        if (!newName || newName === entry.name) return;
        try {
          await api.post('/api/files/rename', { path: ui.joinPath(currentPath, entry.name), new_name: newName });
          ui.toast('已重命名', 'success');
          load(currentPath);
        } catch (err) { ui.toast(err.message, 'error'); }
      });
      const del = h('button', { class: 'topcoat-button topcoat-button--small', type: 'button', text: '删除' });
      del.addEventListener('click', async function () {
        const yes = await ui.confirm('确定删除“' + entry.name + '”' + (entry.is_dir ? '及其全部内容' : '') + '？', { danger: true, confirmText: '删除' });
        if (!yes) return;
        try {
          await api.post('/api/files/delete', { path: ui.joinPath(currentPath, entry.name) });
          ui.toast('已删除', 'success');
          load(currentPath);
        } catch (err) { ui.toast(err.message, 'error'); }
      });
      actions.appendChild(rename);
      actions.appendChild(del);
      row.appendChild(actions);
      return row;
    }

    function renderEntries() {
      if (!entries.length) {
        list.innerHTML = '<div class="topcoat-empty">当前目录为空</div>';
        return;
      }
      if (entries.length > 150) {
        ui.virtualList(list, entries, 38, entryRow);
      } else {
        list.innerHTML = '';
        entries.forEach(function (entry) { list.appendChild(entryRow(entry)); });
      }
    }

    async function uploadFiles(files) {
      if (!files || !files.length) return;
      let ok = 0;
      for (let i = 0; i < files.length; i++) {
        const file = files[i];
        const target = ui.joinPath(currentPath, file.name);
        status.textContent = '上传 ' + (i + 1) + '/' + files.length + '：' + file.name;
        try {
          try {
            await api.upload('/api/files/upload?dir=' + encodeURIComponent(currentPath) + '&name=' + encodeURIComponent(file.name) + '&overwrite=false', file);
          } catch (err) {
            if (!/存在|exist|冲突|conflict/i.test(err.message)) throw err;
            const yes = await ui.confirm('“' + file.name + '”已存在，是否覆盖？', { danger: true, confirmText: '覆盖' });
            if (!yes) continue;
            await api.upload('/api/files/upload?dir=' + encodeURIComponent(currentPath) + '&name=' + encodeURIComponent(file.name) + '&overwrite=true', file);
          }
          ok++;
        } catch (err) {
          ui.toast(file.name + '：' + err.message, 'error');
        }
      }
      status.textContent = '已上传 ' + ok + ' 个文件';
      uploadInput.value = '';
      load(currentPath);
    }

    uploadButton.addEventListener('click', function () { uploadInput.click(); });
    uploadInput.addEventListener('change', function () { uploadFiles(uploadInput.files); });
    mkdirButton.addEventListener('click', async function () {
      const name = await ui.prompt('新建文件夹', '文件夹名称', '');
      if (!name) return;
      try {
        await api.post('/api/files/mkdir', { path: ui.joinPath(currentPath, name) });
        ui.toast('文件夹已创建', 'success');
        load(currentPath);
      } catch (err) { ui.toast(err.message, 'error'); }
    });
    refreshButton.addEventListener('click', function () { load(currentPath); });
    load(currentPath);

    return {
      destroy: function () { disposed = true; }
    };
  }

  window.FluxPages = window.FluxPages || {};
  window.FluxPages.storage = {
    render: function (root) { return render(root); }
  };
  window.FluxPages.browser = openBrowser;
})();

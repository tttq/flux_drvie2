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
      '  <div class="page-actions"><button class="topcoat-button" id="storageReload">刷新</button><button class="topcoat-button--cta" id="storageAdd">添加云盘</button></div>' +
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

    root.querySelector('#storageAdd').addEventListener('click', async function () {
      const ready = await window.Flux.ensureMountConfigured();
      if (!ready) return;
      openEditor(null).then(function (changed) { if (changed) load(); });
    });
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
    let changed = false;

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
        const qrButton = h('button', { class: 'topcoat-button', type: 'button', text: '扫码授权' });
        qrButton.addEventListener('click', startPan115Auth);
        authBox.appendChild(h('div', { class: 'flex' },
          qrButton,
          h('span', { class: 'topcoat-hint', text: '先填写 AppID，再用 115 App 扫码，Token 会自动填入上方。' })
        ));
      }
      if (currentProvider === 'aliyundrive_open' || currentProvider === 'baidupan') {
        const oauthButton = h('button', { class: 'topcoat-button', type: 'button', text: '打开官方授权页' });
        oauthButton.addEventListener('click', startOAuth);
        authBox.appendChild(h('div', { class: 'flex' },
          oauthButton,
          h('span', { class: 'topcoat-hint', text: currentProvider === 'aliyundrive_open'
            ? '填写 Client ID / Client Secret 后，跳转到阿里云盘官方授权页；成功后自动回写 Refresh Token。'
            : '填写 AppKey / SecretKey 后，跳转到百度网盘官方授权页；成功后自动回写 Refresh/ Access Token。' })
        ));
      }
    }

    async function saveStorage(autoSave) {
      const name = nameInput.value.trim();
      if (!name) {
        ui.toast('请填写云盘名称', 'warning');
        nameInput.focus();
        return false;
      }
      if (!currentProvider) {
        ui.toast('请选择云盘类型', 'warning');
        return false;
      }
      const info = providerInfo(currentProvider);
      const config = collectConfig();
      const missing = (info.fields || []).filter(function (field) {
        return field.required && !record && (config[field.name] === undefined || config[field.name] === '');
      });
      if (missing.length) {
        ui.toast('请填写：' + missing.map(function (field) { return field.label; }).join('、'), 'warning');
        return false;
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
        return true;
      } catch (err) {
        ui.toast(err.message, 'error');
        return false;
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
      return config;
    }

    function setFieldValue(name, value) {
      const input = fieldsBox.querySelector('[data-field="' + name + '"]');
      if (input) input.value = value || '';
    }

    function fieldValue(name) {
      const input = fieldsBox.querySelector('[data-field="' + name + '"]');
      return input ? String(input.value || '').trim() : '';
    }

    function oauthCredentials() {
      if (currentProvider === 'baidupan') {
        return { client_id: fieldValue('app_key'), client_secret: fieldValue('secret_key') };
      }
      return { client_id: fieldValue('client_id'), client_secret: fieldValue('client_secret') };
    }

    async function startOAuth() {
      const credentials = oauthCredentials();
      if (!record && (!credentials.client_id || !credentials.client_secret)) {
        ui.toast(currentProvider === 'baidupan' ? '请先填写 AppKey 与 SecretKey' : '请先填写 Client ID 与 Client Secret', 'warning');
        return;
      }
      // 先同步打开窗口，避免 await 之后被浏览器拦截。
      const popup = window.open('', '_blank', 'width=920,height=760');
      let start;
      try {
        start = await api.post('/api/storages/oauth/start', {
          provider: currentProvider,
          client_id: credentials.client_id,
          client_secret: credentials.client_secret,
          storage_id: record ? record.id : undefined
        });
      } catch (err) {
        if (popup) popup.close();
        ui.toast(err.message, 'error');
        return;
      }
      if (popup) popup.location.href = start.authorize_url;
      const status = h('div', { class: 'small mt-12', text: popup ? '已打开官方授权页，请在浏览器中完成登录…' : '浏览器拦截了弹窗，请点击下方链接打开官方授权页。' });
      const link = h('a', { href: start.authorize_url, target: '_blank', rel: 'noopener', text: start.authorize_url });
      const body = h('div', null,
        h('div', { class: 'notice' },
          h('span', { class: 'notice__icon', text: 'ⓘ' }),
          h('div', null,
            h('strong', { text: '官方授权登录' }),
            h('div', { class: 'mt-8', text: '这是网盘官方登录页，FluxDrive 不会接触你的账号密码。授权回调地址：' + start.redirect_uri })
          )
        ),
        status,
        h('div', { class: 'topcoat-hint mt-12', style: 'word-break:break-all' }, link)
      );
      const dialog = ui.modal({ title: '等待网盘授权', body: body, actions: [{ label: '取消' }] });
      let stopped = false;
      let attempts = 0;
      let timer = null;
      function stop() {
        stopped = true;
        if (timer) window.clearInterval(timer);
        timer = null;
      }
      async function tick() {
        if (stopped) return;
        attempts += 1;
        if (attempts > 150) {
          status.textContent = '授权超时，请关闭后重新发起';
          stop();
          return;
        }
        try {
          const result = await api.get('/api/storages/oauth/result?state=' + encodeURIComponent(start.state), { cacheTtl: 0 });
          if (stopped) return;
          if (result.status === 'ok') {
            stop();
            const token = result.token || {};
            setFieldValue('access_token', token.access_token || '');
            setFieldValue('refresh_token', token.refresh_token || '');
            status.textContent = '授权成功，凭证已自动写入。';
            status.style.color = '#007a00';
            ui.toast('网盘授权成功', 'success');
            if (record) {
              changed = true;
              status.textContent = '授权成功，云端凭证已自动保存；关闭编辑窗口后列表会刷新。';
            } else {
              const name = nameInput.value.trim();
              if (name) {
                status.textContent = '授权成功，正在保存云盘…';
                const saved = await saveStorage();
                if (!saved) status.textContent = '授权成功，但保存失败，请检查表单后重试。';
              } else {
                status.textContent = '授权成功，请填写云盘名称后点击“保存”。';
              }
            }
            window.setTimeout(function () { dialog.close(); }, 900);
            return;
          }
          if (result.status === 'error') {
            status.textContent = '授权失败：' + (result.message || '未知错误');
            status.style.color = '#ee1111';
            stop();
            return;
          }
          status.textContent = '已打开官方授权页，等待授权结果…';
        } catch (err) {
          status.textContent = '查询授权结果失败：' + err.message;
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
      const clientInput = fieldsBox.querySelector('[data-field="client_id"]');
      const clientId = clientInput ? clientInput.value.trim() : '';
      if (!clientId) {
        ui.toast('请先填写 115 开放平台 AppID', 'warning');
        if (clientInput) clientInput.focus();
        return;
      }
      let start;
      try {
        start = await api.post('/api/storages/115/qrcode', { client_id: clientId });
      } catch (err) {
        ui.toast(err.message, 'error');
        return;
      }
      const image = h('img', {
        src: start.qrcode_image,
        alt: '115 登录二维码',
        style: 'width:220px;height:220px;display:block;margin:0 auto;border:1px solid #e7e7e7;border-radius:10px;background:#fff'
      });
      const status = h('div', { class: 'small mt-12', style: 'text-align:center;color:#666', text: '等待扫码…' });
      const hint = h('div', { class: 'topcoat-hint', style: 'text-align:center', text: '请使用 115 App 扫描二维码，并在手机上确认登录' });
      const dialog = ui.modal({
        title: '115 扫码授权',
        body: h('div', null, image, status, hint),
        actions: [{ label: '关闭' }]
      });
      let stopped = false;
      let attempts = 0;
      let timer = null;
      function stop() {
        stopped = true;
        if (timer) window.clearInterval(timer);
        timer = null;
      }
      async function tick() {
        if (stopped) return;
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
            setFieldValue('access_token', result.access_token);
            setFieldValue('refresh_token', result.refresh_token);
            status.textContent = '授权成功，Token 已自动填入';
            status.style.color = '#007a00';
            stop();
            ui.toast('115 授权成功', 'success');
            if (nameInput.value.trim()) {
              status.textContent = '授权成功，正在保存云盘…';
              const saved = await saveStorage(true);
              status.textContent = saved ? '授权成功，凭证已自动保存' : '授权成功，但保存失败，请检查表单';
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

/* 系统设置：缓存、性能、任务、WebDAV 账号与系统信息。 */
(function () {
  'use strict';
  const api = window.FluxAPI;
  const ui = window.FluxUI;
  const h = ui.h;

  window.FluxPages = window.FluxPages || {};

  function field(label, input, hint) {
    return h('div', { class: 'topcoat-field' },
      h('label', { text: label }),
      input,
      hint ? h('div', { class: 'topcoat-hint', text: hint }) : null
    );
  }

  function numberInput(value, min, max, step) {
    return h('input', {
      class: 'topcoat-text-input', type: 'number',
      value: value === undefined || value === null ? '' : value,
      min: min, max: max, step: step || 1
    });
  }

  window.FluxPages.setting = {
    render: function (root) {
      root.innerHTML = '' +
        '<div class="page-head">' +
        '  <div><h1>系统设置</h1><p>运行时参数、WebDAV 独立账号与系统信息</p></div>' +
        '  <div class="page-actions"><button class="topcoat-button" id="settingReload">刷新</button><button class="topcoat-button--cta" id="settingSave">保存设置</button></div>' +
        '</div>' +
        '<div class="topcoat-tabs" id="settingTabs">' +
        '  <button class="topcoat-tabs__item topcoat-tabs__item--active" data-tab="runtime" type="button">运行时</button>' +
        '  <button class="topcoat-tabs__item" data-tab="accounts" type="button">WebDAV 账号</button>' +
        '  <button class="topcoat-tabs__item" data-tab="system" type="button">系统信息</button>' +
        '</div>' +
        '<div data-panel="runtime">' +
        '  <div class="grid grid--2">' +
        '    <div class="topcoat-card"><div class="section__head"><h2>缓存</h2></div><div id="cacheForm"></div></div>' +
        '    <div class="topcoat-card"><div class="section__head"><h2>任务与日志</h2></div><div id="taskForm"></div></div>' +
        '  </div>' +
        '  <div class="topcoat-card section"><div class="section__head"><h2>性能与缓冲区</h2></div><div id="perfForm"></div></div>' +
        '  <div class="topcoat-card section"><div class="section__head"><h2>安全与维护</h2></div><div id="securityBox"></div><div class="mt-16 flex"><button class="topcoat-button" id="clearCacheButton">清空元数据缓存</button></div></div>' +
        '</div>' +
        '<div data-panel="accounts" class="hidden">' +
        '  <div class="topcoat-card"><div class="section__head"><h2>WebDAV 访问</h2><button class="topcoat-button--cta topcoat-button--small" id="addDavUser">添加账号</button></div>' +
        '    <div id="davStatus" class="mb-16"></div>' +
        '    <div class="table-wrap"><table class="topcoat-table"><thead><tr><th>用户名</th><th>根目录</th><th>权限</th><th>状态</th><th>创建时间</th><th style="text-align:right">操作</th></tr></thead><tbody id="davUsers"></tbody></table></div>' +
        '  </div>' +
        '</div>' +
        '<div data-panel="system" class="hidden"><div class="topcoat-card"><div class="section__head"><h2>系统信息</h2></div><div id="systemInfo"></div></div></div>';

      const cacheForm = root.querySelector('#cacheForm');
      const taskForm = root.querySelector('#taskForm');
      const perfForm = root.querySelector('#perfForm');
      const securityBox = root.querySelector('#securityBox');
      const systemInfo = root.querySelector('#systemInfo');
      const davUsers = root.querySelector('#davUsers');
      const davStatus = root.querySelector('#davStatus');
      const saveButton = root.querySelector('#settingSave');
      const reloadButton = root.querySelector('#settingReload');
      let settings = null;
      let davState = null;
      let disposed = false;

      root.querySelector('#settingTabs').addEventListener('click', function (event) {
        const button = event.target.closest('[data-tab]');
        if (!button) return;
        root.querySelectorAll('.topcoat-tabs__item').forEach(function (item) {
          item.classList.toggle('topcoat-tabs__item--active', item === button);
        });
        root.querySelectorAll('[data-panel]').forEach(function (panel) {
          panel.classList.toggle('hidden', panel.dataset.panel !== button.dataset.tab);
        });
      });

      async function load() {
        try {
          const [settingsData, system, users, webdav] = await Promise.all([
            api.get('/api/settings', { cacheTtl: 0 }),
            api.get('/api/settings/system', { cacheTtl: 0 }),
            api.get('/api/webdav/users', { cacheTtl: 0 }),
            api.get('/api/webdav/status', { cacheTtl: 0 }).catch(function () { return null; })
          ]);
          if (disposed) return;
          settings = settingsData;
          davState = webdav;
          renderSettings(settingsData);
          renderSystem(system);
          renderUsers(users.items || []);
          renderDavStatus(webdav);
        } catch (err) {
          if (!disposed) ui.toast(err.message, 'error');
        }
      }

      function renderSettings(data) {
        const cache = data.cache || {};
        const perf = data.performance || {};
        const tasks = data.tasks || {};
        const logging = data.logging || {};
        const security = data.security || {};
        const webdav = data.webdav || {};
        cacheForm.innerHTML = '';
        const cacheSizeInput = numberInput(cache.meta_cache_size, 100, 1000000);
        cacheSizeInput.disabled = true;
        const preloadDepthInput = numberInput(cache.preload_depth === undefined ? 10 : cache.preload_depth, 1, 64);
        preloadDepthInput.id = 'preloadDepth';
        cacheForm.appendChild(h('div', { class: 'settings-grid' },
          field('元数据缓存 TTL（秒）', numberInput(cache.meta_cache_ttl, 1, 86400), '目录列表缓存时间，过大可能看不到云端变更'),
          field('云盘缓存条目上限', cacheSizeInput, '由配置文件 cache.meta_cache_size 控制，重启后生效'),
          field('目录预加载', toggleInput('cacheDirPreload', cache.dir_preload !== false)),
          field('预加载深度', preloadDepthInput, '默认 10 层，可配置 1-64 层；超过深度的目录按需加载')
        ));
        taskForm.innerHTML = '';
        const taskBox = h('div', { class: 'settings-grid' },
          field('任务并发数', numberInput(tasks.max_concurrent, 1, 32), '同时运行的跨云复制任务数，重启后生效'),
          field('完成记录保留', numberInput(tasks.keep_finished, 0, 100000), '保留的已完成任务条数'),
          h('div', { class: 'topcoat-field' },
            h('label', { text: '日志级别' }),
            h('select', { class: 'topcoat-select', id: 'logLevel' },
              ['trace', 'debug', 'info', 'warn', 'error'].map(function (level) {
                return h('option', { value: level, text: level, selected: logging.level === level });
              })
            ),
            h('div', { class: 'topcoat-hint', text: '修改后重启服务生效' })
          ),
          h('div', { class: 'topcoat-field' },
            h('label', { text: 'WebDAV 服务' }),
            toggleInput('webdavEnabled', webdav.enabled !== false, '启用 / 停用 WebDAV 出口')
          )
        );
        taskForm.appendChild(taskBox);
        perfForm.innerHTML = '';
        perfForm.appendChild(h('div', { class: 'settings-grid' },
          field('默认分块（MB）', numberInput(Math.round((perf.default_chunk_size || 4194304) / 1048576 * 100) / 100, 0.0625, 64, 0.25), '范围 64KB - 64MB'),
          field('最小分块（MB）', numberInput(Math.round((perf.min_chunk_size || 1048576) / 1048576 * 100) / 100, 0.0625, 64, 0.25)),
          field('最大分块（MB）', numberInput(Math.round((perf.max_chunk_size || 16777216) / 1048576 * 100) / 100, 0.0625, 64, 0.25)),
          field('单云盘并发', numberInput(perf.max_concurrent_per_storage, 1, 64)),
          field('写入缓冲上限（MB）', numberInput(perf.max_buffer_memory_mb, 8, 8192), '所有写入会话共享的内存上限'),
          field('流式缓冲（KB）', numberInput(perf.stream_buffer_kb, 64, 65536)),
          field('预读', toggleInput('enableReadahead', perf.enable_readahead !== false)),
          field('预读块数', numberInput(perf.readahead_chunks, 1, 32)),
          field('最大重试次数', numberInput(perf.max_retries, 0, 20), '云盘读取失败时的最大重试次数')
        ));
        securityBox.innerHTML = '';
        const securityToggle = h('input', { type: 'checkbox', id: 'securityEnabled', checked: security.enabled !== false });
        const securityHint = h('div', {
          class: 'notice notice--warning mt-8' + (security.enabled !== false ? ' hidden' : '')
        });
        securityHint.innerHTML = '<span class="notice__icon">!</span><div>关闭后，新接入的云盘默认以明文保存文件名和内容；已有加密云盘仍会用现有密钥读取，但不会自动解密或迁移。</div>';
        securityToggle.addEventListener('change', async function () {
          if (!securityToggle.checked) {
            const yes = await ui.confirm('关闭默认加密后，新接入的云盘文件名和内容会以明文写入云端。已有加密数据不会被自动解密。确定关闭？', {
              danger: true,
              title: '关闭默认加密',
              confirmText: '仍然关闭'
            });
            if (!yes) {
              securityToggle.checked = true;
              return;
            }
          }
          securityHint.classList.toggle('hidden', securityToggle.checked);
        });
        securityBox.appendChild(h('div', { class: 'toggle-row' },
          h('div', null,
            h('div', { class: 'toggle-row__title', text: '默认文件名/内容加密' }),
            h('div', { class: 'toggle-row__desc', text: '新接入云盘默认启用；每个挂载路径仍可单独覆盖' })
          ),
          h('label', { class: 'topcoat-toggle' }, securityToggle, h('span', { class: 'topcoat-toggle__track' }), h('span', { text: '启用' }))
        ));
        securityBox.appendChild(securityHint);
        securityBox.appendChild(h('div', { class: 'toggle-row' },
          h('div', null,
            h('div', { class: 'toggle-row__title', text: '加密密钥' }),
            h('div', { class: 'toggle-row__desc', text: security.encrypted ? '已就绪（首次启动自动生成，数据库与数据目录双重保存）' : '未就绪' })
          ),
          ui.badge(security.encrypted ? '密钥已就绪' : '缺少密钥', security.encrypted ? 'success' : 'warning')
        ));
        securityBox.appendChild(h('div', { class: 'toggle-row' },
          h('div', null,
            h('div', { class: 'toggle-row__title', text: '旧版加密路径' }),
            h('div', { class: 'toggle-row__desc mono', text: (security.encrypted_paths || []).join(', ') || '无' })
          )
        ));
        securityBox.appendChild(h('div', { class: 'toggle-row' },
          h('div', null,
            h('div', { class: 'toggle-row__title', text: '数据目录' }),
            h('div', { class: 'toggle-row__desc mono', text: (data.server && data.server.data_dir) || '-' })
          )
        ));
      }

      function toggleInput(id, checked, label) {
        const input = h('input', { type: 'checkbox', id: id, checked: !!checked });
        return h('label', { class: 'topcoat-toggle', style: 'height:34px' }, input, h('span', { class: 'topcoat-toggle__track' }), h('span', { text: label || '启用' }));
      }

      function renderSystem(system) {
        const rows = [
          ['版本', system.version],
          ['Rust 版本', system.rust_version || '-'],
          ['系统 / 架构', (system.os || '-') + ' / ' + (system.arch || '-')],
          ['主机名', system.hostname],
          ['进程 PID', system.pid],
          ['运行时间', ui.duration(system.uptime || 0)],
          ['数据目录', system.data_dir],
          ['数据库', system.db_path + '（' + ui.formatBytes(system.db_size || 0) + '）'],
          ['临时目录', system.temp_dir],
          ['节点数量', (system.nodes || 0).toLocaleString('zh-CN')],
          ['写入缓冲', ui.formatBytes(system.memory_used || 0) + ' / ' + ui.formatBytes(system.memory_limit || 0)],
          ['FUSE', system.fuse_supported ? '支持' : '当前平台不支持'],
          ['WebDAV', (system.webdav && system.webdav.enabled ? '已启用 ' : '已停用 ') + ((system.webdav && system.webdav.path) || '')]
        ];
        systemInfo.innerHTML = rows.map(function (row) {
          return '<div class="toggle-row"><div class="toggle-row__title">' + ui.escapeHtml(row[0]) + '</div><div class="muted small mono" style="text-align:right;max-width:70%;word-break:break-all">' + ui.escapeHtml(String(row[1] === undefined || row[1] === null ? '-' : row[1])) + '</div></div>';
        }).join('');
      }

      function renderDavStatus(webdav) {
        if (!webdav) { davStatus.innerHTML = '<div class="topcoat-empty">WebDAV 状态不可用</div>'; return; }
        davStatus.innerHTML = '<div class="notice"><span class="notice__icon">ⓘ</span><div><strong>' + (webdav.enabled ? 'WebDAV 已启用' : 'WebDAV 已停用') + '</strong><br>' +
          '地址：<span class="mono">' + ui.escapeHtml(webdav.url || (location.origin + (webdav.path || '/dav'))) + '</span><br>' +
          '匿名访问：' + (webdav.anonymous ? '允许' : '不允许') + ' · 独立账号：' + (webdav.users || 0) + ' 个</div></div>';
      }

      function renderUsers(items) {
        davUsers.innerHTML = items.length ? items.map(function (user) {
          return '<tr data-id="' + ui.escapeHtml(user.id) + '"><td><strong>' + ui.escapeHtml(user.username) + '</strong></td>' +
            '<td class="mono">' + ui.escapeHtml(user.root_path) + '</td>' +
            '<td>' + (user.read_only ? ui.badge('只读', 'warning') : ui.badge('读写', 'success')) + '</td>' +
            '<td>' + (user.enabled ? ui.badge('启用', 'success') : ui.badge('停用', '')) + '</td>' +
            '<td class="small muted">' + ui.escapeHtml(ui.formatTime(user.created_at)) + '</td>' +
            '<td><div class="table-actions"><button class="topcoat-button topcoat-button--small" data-action="edit" data-id="' + ui.escapeHtml(user.id) + '">编辑</button>' +
            '<button class="topcoat-button topcoat-button--small" data-action="delete" data-id="' + ui.escapeHtml(user.id) + '">删除</button></div></td></tr>';
        }).join('') : '<tr><td colspan="6" class="topcoat-empty">还没有独立 WebDAV 账号（可直接使用管理后台账号）</td></tr>';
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

      davUsers.addEventListener('click', async function (event) {
        const button = event.target.closest('button[data-action]');
        if (!button) return;
        const id = button.dataset.id;
        try {
          if (button.dataset.action === 'delete') {
            const yes = await ui.confirm('删除该 WebDAV 账号？', { danger: true, confirmText: '删除' });
            if (!yes) return;
            await api.del('/api/webdav/users/' + encodeURIComponent(id));
            ui.toast('账号已删除', 'success');
            load();
          }
          if (button.dataset.action === 'edit') {
            const data = await api.get('/api/webdav/users', { cacheTtl: 0 });
            const user = (data.items || []).find(function (item) { return item.id === id; });
            if (user) openUserEditor(user);
          }
        } catch (err) { ui.toast(err.message, 'error'); }
      });

      root.querySelector('#addDavUser').addEventListener('click', function () { openUserEditor(null); });

      saveButton.addEventListener('click', async function () {
        if (!settings) return;
        const chunkMb = function (selector) {
          const input = perfForm.querySelector(selector);
          return Math.round(parseFloat(input && input.value || '0') * 1024 * 1024);
        };
        const value = function (selector) {
          const input = cacheForm.querySelector(selector) || taskForm.querySelector(selector) || perfForm.querySelector(selector);
          return input ? input.value : undefined;
        };
        const checked = function (id, fallback) {
          const input = taskForm.querySelector('#' + id) || cacheForm.querySelector('#' + id) || perfForm.querySelector('#' + id) || securityBox.querySelector('#' + id);
          return input ? input.checked : fallback;
        };
        const perfInputs = perfForm.querySelectorAll('input[type="number"]');
        const payload = {
          cache: {
            meta_cache_ttl: parseInt(cacheForm.querySelector('input[type="number"]').value, 10),
            dir_preload: checked('cacheDirPreload', true),
            preload_depth: parseInt(cacheForm.querySelector('#preloadDepth').value, 10) || 10,
            enabled: true
          },
          performance: {
            default_chunk_size: Math.round(parseFloat(perfInputs[0].value) * 1024 * 1024),
            min_chunk_size: Math.round(parseFloat(perfInputs[1].value) * 1024 * 1024),
            max_chunk_size: Math.round(parseFloat(perfInputs[2].value) * 1024 * 1024),
            max_concurrent_per_storage: parseInt(perfInputs[3].value, 10),
            max_buffer_memory_mb: parseInt(perfInputs[4].value, 10),
            stream_buffer_kb: parseInt(perfInputs[5].value, 10),
            enable_readahead: checked('enableReadahead', true),
            readahead_chunks: parseInt(perfInputs[6].value, 10),
            max_retries: parseInt(perfInputs[7].value, 10)
          },
          tasks: {
            max_concurrent: parseInt(taskForm.querySelectorAll('input[type="number"]')[0].value, 10),
            keep_finished: parseInt(taskForm.querySelectorAll('input[type="number"]')[1].value, 10)
          },
          logging: {
            level: taskForm.querySelector('#logLevel').value
          },
          webdav: {
            enabled: checked('webdavEnabled', false)
          },
          security: {
            enabled: checked('securityEnabled', true)
          }
        };
        saveButton.disabled = true;
        try {
          const data = await api.put('/api/settings', payload);
          settings = data;
          ui.toast('设置已保存（标注“重启后生效”的项目需重启服务）', 'success');
          load();
        } catch (err) {
          ui.toast(err.message, 'error');
        } finally {
          saveButton.disabled = false;
        }
      });

      root.querySelector('#clearCacheButton').addEventListener('click', async function () {
        try {
          await api.post('/api/settings/cache/clear', {});
          ui.toast('缓存已清空', 'success');
        } catch (err) { ui.toast(err.message, 'error'); }
      });

      reloadButton.addEventListener('click', load);
      load();

      return { destroy: function () { disposed = true; } };
    }
  };
})();

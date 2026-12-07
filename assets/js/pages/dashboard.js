/* 仪表盘页面。 */
(function () {
  'use strict';
  const api = window.FluxAPI;
  const ui = window.FluxUI;
  const h = ui.h;

  window.FluxPages = window.FluxPages || {};

  window.FluxPages.dashboard = {
    render: function (root) {
      root.innerHTML = '' +
        '<div class="page-head">' +
        '  <div><h1>仪表盘</h1><p>系统概览、云盘容量、任务与实时带宽</p></div>' +
        '  <div class="page-actions"><button class="topcoat-button" id="dashRefresh">刷新</button></div>' +
        '</div>' +
        '<div class="grid grid--stats" id="dashStats"></div>' +
        '<div class="grid grid--2 section">' +
        '  <div class="topcoat-card"><div class="section__head"><h2>实时带宽</h2><span class="small muted" id="dashBandwidthLabel">-</span></div><div class="chart-box"><canvas id="bandwidthChart"></canvas></div></div>' +
        '  <div class="topcoat-card"><div class="section__head"><h2>系统状态</h2></div><div id="dashSystem"></div></div>' +
        '</div>' +
        '<div class="section topcoat-card"><div class="section__head"><h2>云盘</h2><a class="topcoat-button--quiet topcoat-button" href="#/storage">管理云盘</a></div><div class="table-wrap"><table class="topcoat-table"><thead><tr><th>名称</th><th>类型</th><th>挂载点</th><th>容量</th><th>状态</th></tr></thead><tbody id="dashStorages"></tbody></table></div></div>' +
        '<div class="section topcoat-card"><div class="section__head"><h2>最近任务</h2><a class="small" href="#/task">查看全部</a></div><div class="table-wrap"><table class="topcoat-table"><thead><tr><th>任务</th><th>进度</th><th>状态</th><th>速度</th></tr></thead><tbody id="dashTasks"></tbody></table></div></div>' +
        '<div class="grid grid--2 section">' +
        '  <div class="topcoat-card"><div class="section__head"><h2>最近事件</h2><a class="small" href="#/task">查看任务</a></div><div class="event-list" id="dashEvents"></div></div>' +
        '  <div class="topcoat-card"><div class="section__head"><h2>快捷操作</h2></div><div id="dashQuick"></div></div>' +
        '</div>';

      const statsEl = root.querySelector('#dashStats');
      const systemEl = root.querySelector('#dashSystem');
      const storagesEl = root.querySelector('#dashStorages');
      const tasksEl = root.querySelector('#dashTasks');
      const eventsEl = root.querySelector('#dashEvents');
      const quickEl = root.querySelector('#dashQuick');
      const bandwidthLabel = root.querySelector('#dashBandwidthLabel');
      const refreshButton = root.querySelector('#dashRefresh');
      const canvas = root.querySelector('#bandwidthChart');
      const points = [];
      let recentTasks = [];
      let overviewTimer = null;
      let bandwidthTimer = null;
      let disposed = false;

      function renderStats(data) {
        const tasks = data.tasks || {};
        const disk = data.disk || {};
        const io = data.io || {};
        const cache = data.cache || {};
        const totalCache = (cache.hits || 0) + (cache.misses || 0);
        const hitRate = totalCache > 0 ? (cache.hits / totalCache * 100) : 0;
        const cards = [
          { label: '云盘', value: (data.enabled_storage_count || 0) + ' / ' + (data.storage_count || 0), sub: '已启用 / 全部', icon: '☁' },
          { label: '存储用量', value: ui.formatBytes(disk.used) + ' / ' + ui.formatBytes(disk.total), sub: (disk.usage || 0).toFixed(1) + '% 已使用', icon: '▤', progress: disk.usage, progressType: disk.usage > 90 ? 'danger' : disk.usage > 75 ? 'warning' : 'success' },
          { label: '活跃任务', value: (tasks.running || 0) + ' 运行 / ' + (tasks.pending || 0) + ' 排队', sub: '累计 ' + (tasks.total || 0) + ' 个任务', icon: '⇅' },
          { label: '实时带宽', value: ui.formatSpeed(io.download_bps || 0), sub: '上传 ' + ui.formatSpeed(io.upload_bps || 0), icon: '↯' }
        ];
        statsEl.innerHTML = cards.map(function (card) {
          return '<div class="topcoat-card stat-card">' +
            '<div class="stat-card__icon">' + card.icon + '</div>' +
            '<div class="stat-card__label">' + ui.escapeHtml(card.label) + '</div>' +
            '<div class="stat-card__value">' + ui.escapeHtml(card.value) + '</div>' +
            (card.progress !== undefined ? '<div class="mt-8">' + ui.progress(card.progress, card.progressType) + '</div>' : '') +
            '<div class="stat-card__sub">' + ui.escapeHtml(card.sub) + '</div>' +
            '</div>';
        }).join('');

        const systemRows = [
          ['节点数量', (data.nodes || 0).toLocaleString('zh-CN')],
          ['写入缓冲', ui.formatBytes(data.memory ? data.memory.used : 0) + ' / ' + ui.formatBytes(data.memory ? data.memory.limit : 0)],
          ['元数据缓存', (cache.entries || 0) + ' 项 · 命中率 ' + hitRate.toFixed(1) + '%'],
          ['运行时间', ui.duration(data.uptime || 0)],
          ['平台', (data.platform || '-') + ' / ' + (data.arch || '-')],
          ['FUSE', data.fuse_supported ? '支持' : '当前平台不支持'],
          ['WebDAV', (data.webdav && data.webdav.enabled ? '已启用' : '已停用') + ' · ' + ((data.webdav && data.webdav.path) || '')],
          ['版本', data.version || '-']
        ];
        systemEl.innerHTML = systemRows.map(function (row) {
          return '<div class="toggle-row"><div class="toggle-row__title">' + ui.escapeHtml(row[0]) + '</div><div class="muted small">' + ui.escapeHtml(row[1]) + '</div></div>';
        }).join('');

        const storages = data.storages || [];
        storagesEl.innerHTML = storages.length ? storages.map(function (item) {
          const quota = item.quota;
          const quotaText = quota ? ui.formatBytes(quota.used) + ' / ' + ui.formatBytes(quota.total) : '未知';
          const usage = quota ? quota.usage : 0;
          return '<tr>' +
            '<td><strong>' + ui.escapeHtml(item.name) + '</strong>' + (item.last_error ? '<div class="topcoat-error">' + ui.escapeHtml(item.last_error) + '</div>' : '') + '</td>' +
            '<td class="mono">' + ui.escapeHtml(item.provider) + '</td>' +
            '<td class="mono">' + ui.escapeHtml(item.mount_path) + '</td>' +
            '<td class="quota-cell">' + ui.escapeHtml(quotaText) + (quota ? '<div class="mt-8">' + ui.progress(usage, usage > 90 ? 'danger' : usage > 75 ? 'warning' : '') + '</div>' : '') + '</td>' +
            '<td><span class="status-dot ' + (item.enabled ? 'status-dot--ok' : '') + '"></span>' + (item.enabled ? '已启用' : '已停用') + '</td>' +
            '</tr>';
        }).join('') : '<tr><td colspan="5" class="topcoat-empty">还没有接入云盘，前往“云盘管理”添加。</td></tr>';

        tasksEl.innerHTML = recentTasks.length ? recentTasks.map(function (task) {
          const progress = Math.max(0, Math.min(100, Number(task.progress) || 0));
          return '<tr>' +
            '<td><div class="truncate" style="max-width:360px" title="' + ui.escapeHtml(task.name || task.source) + '">' + ui.escapeHtml(task.name || task.id) + '</div>' +
            '<div class="small muted mono truncate">' + ui.escapeHtml(task.source || '') + ' → ' + ui.escapeHtml(task.target || '') + '</div></td>' +
            '<td class="task-progress"><div class="task-progress__meta"><span>' + ui.formatBytes(task.transferred || 0) + ' / ' + ui.formatBytes(task.total || 0) + '</span><span>' + progress.toFixed(1) + '%</span></div>' + ui.progress(progress, task.status === 'failed' ? 'danger' : task.status === 'done' ? 'success' : '') + '</td>' +
            '<td>' + ui.statusBadge(task.status) + '</td>' +
            '<td class="small">' + (task.status === 'running' ? ui.formatSpeed(task.speed || 0) : '<span class="muted">-</span>') + '</td>' +
            '</tr>';
        }).join('') : '<tr><td colspan="4" class="topcoat-empty">暂无任务，前往任务中心创建跨云复制。</td></tr>';

        const events = data.events || [];
        eventsEl.innerHTML = events.length ? events.slice().reverse().map(function (event) {
          const kind = event.kind || 'modify';
          const kindText = { create: '创建', delete: '删除', move: '移动', modify: '修改', attr: '属性', refresh: '刷新' }[kind] || kind;
          return '<div class="event-row">' +
            '<span class="event-kind event-kind--' + ui.escapeHtml(kind) + '">' + ui.escapeHtml(kindText) + '</span>' +
            '<span class="flex-1 truncate" title="' + ui.escapeHtml(event.name || '') + '">' + ui.escapeHtml(event.name || event.inode || '-') + '</span>' +
            '<span class="muted small">' + ui.escapeHtml(event.time || ui.timeAgo(event.ts)) + '</span>' +
            '</div>';
        }).join('') : '<div class="topcoat-empty">暂无事件</div>';

        quickEl.innerHTML = '' +
          '<div class="grid" style="grid-template-columns:1fr 1fr;gap:10px">' +
          '<a class="topcoat-button" href="#/storage">添加云盘</a>' +
          '<a class="topcoat-button" href="#/task">新建复制任务</a>' +
          '<a class="topcoat-button" href="#/mount">查看挂载</a>' +
          '<a class="topcoat-button" href="#/setting">系统设置</a>' +
          '</div>' +
          '<div class="mt-16">' +
          '<div class="toggle-row"><div><div class="toggle-row__title">数据目录</div><div class="toggle-row__desc mono">' + ui.escapeHtml(data.data_dir || '-') + '</div></div></div>' +
          '<div class="toggle-row"><div><div class="toggle-row__title">数据库大小</div><div class="toggle-row__desc">' + ui.formatBytes(data.db_size || 0) + '</div></div></div>' +
          '<div class="toggle-row"><div><div class="toggle-row__title">主机</div><div class="toggle-row__desc">' + ui.escapeHtml(data.hostname || '-') + '</div></div></div>' +
          '</div>';
        bandwidthLabel.textContent = '下载 ' + ui.formatSpeed(io.download_bps || 0) + ' · 上传 ' + ui.formatSpeed(io.upload_bps || 0);
      }

      async function load() {
        try {
          const [data, taskData] = await Promise.all([
            api.get('/api/dashboard/overview', { cacheTtl: 800 }),
            api.get('/api/tasks?limit=6', { cacheTtl: 0 }).catch(function () { return { items: [] }; })
          ]);
          if (disposed) return;
          recentTasks = taskData.items || [];
          renderStats(data);
        } catch (err) {
          if (!disposed) ui.toast(err.message, 'error');
        }
      }

      async function loadBandwidth() {
        try {
          const snapshot = await api.get('/api/dashboard/bandwidth', { cacheTtl: 0 });
          if (disposed) return;
          points.push({ down: snapshot.download_bps || 0, up: snapshot.upload_bps || 0 });
          if (points.length > 80) points.shift();
          drawChart();
          bandwidthLabel.textContent = '下载 ' + ui.formatSpeed(snapshot.download_bps || 0) + ' · 上传 ' + ui.formatSpeed(snapshot.upload_bps || 0);
        } catch (err) { /* dashboard 轮询失败不打扰用户 */ }
      }

      function drawChart() {
        if (!canvas || disposed) return;
        const dpr = window.devicePixelRatio || 1;
        const width = canvas.clientWidth || 500;
        const height = canvas.clientHeight || 150;
        if (canvas.width !== Math.floor(width * dpr) || canvas.height !== Math.floor(height * dpr)) {
          canvas.width = Math.floor(width * dpr);
          canvas.height = Math.floor(height * dpr);
        }
        const ctx = canvas.getContext('2d');
        ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
        ctx.clearRect(0, 0, width, height);
        ctx.strokeStyle = '#e5e5e5';
        ctx.lineWidth = 1;
        for (let i = 1; i < 4; i++) {
          const y = height * i / 4;
          ctx.beginPath(); ctx.moveTo(0, y); ctx.lineTo(width, y); ctx.stroke();
        }
        if (points.length === 0) {
          ctx.fillStyle = '#999';
          ctx.font = '12px system-ui';
          ctx.fillText('等待带宽数据…', 12, 22);
          return;
        }
        const max = Math.max(1024, ...points.map(function (p) { return Math.max(p.down, p.up); }));
        function line(key, color) {
          ctx.beginPath();
          ctx.strokeStyle = color;
          ctx.lineWidth = 2;
          points.forEach(function (point, index) {
            const x = points.length === 1 ? width : index * (width / (points.length - 1));
            const y = height - (point[key] / max) * (height - 12) - 4;
            if (index === 0) ctx.moveTo(x, y); else ctx.lineTo(x, y);
          });
          ctx.stroke();
        }
        line('down', '#2d89ef');
        line('up', '#00a300');
        ctx.fillStyle = '#2d89ef';
        ctx.font = '11px system-ui';
        ctx.fillText('下载', 6, 13);
        ctx.fillStyle = '#00a300';
        ctx.fillText('上传', 40, 13);
      }

      refreshButton.addEventListener('click', function () { load(); loadBandwidth(); });
      load();
      loadBandwidth();
      overviewTimer = setInterval(load, 5000);
      bandwidthTimer = setInterval(loadBandwidth, 2000);
      const resizeHandler = ui.debounce(drawChart, 150);
      window.addEventListener('resize', resizeHandler);

      return {
        onFileEvent: ui.debounce(function () { load(); }, 600),
        destroy: function () {
          disposed = true;
          clearInterval(overviewTimer);
          clearInterval(bandwidthTimer);
          window.removeEventListener('resize', resizeHandler);
        }
      };
    }
  };
})();

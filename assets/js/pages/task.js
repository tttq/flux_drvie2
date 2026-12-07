/* 任务中心：跨云复制任务创建、进度与断点控制。 */
(function () {
  'use strict';
  const api = window.FluxAPI;
  const ui = window.FluxUI;
  const h = ui.h;

  window.FluxPages = window.FluxPages || {};

  window.FluxPages.task = {
    render: function (root) {
      root.innerHTML = '' +
        '<div class="page-head">' +
        '  <div><h1>任务中心</h1><p>跨云复制、目录搬运与断点续传（支持暂停 / 继续 / 取消）</p></div>' +
        '  <div class="page-actions"><button class="topcoat-button" id="taskClear">清理已完成</button><button class="topcoat-button" id="taskReload">刷新</button></div>' +
        '</div>' +
        '<div class="grid grid--stats" id="taskStats"></div>' +
        '<div class="section topcoat-card">' +
        '  <div class="section__head"><h2>新建复制任务</h2><span class="small muted">源和目标都使用虚拟文件系统路径，例如 /阿里云盘/照片 或 /local/data</span></div>' +
        '  <div class="topcoat-form-row">' +
        '    <div class="topcoat-field"><label>源路径</label><input class="topcoat-text-input" id="taskSource" placeholder="/源云盘/目录或文件"></div>' +
        '    <div class="topcoat-field"><label>目标目录</label><input class="topcoat-text-input" id="taskTarget" placeholder="/目标云盘/目标目录"></div>' +
        '    <div class="topcoat-field"><label>选项</label><label class="topcoat-toggle" style="height:34px"><input type="checkbox" id="taskOverwrite"><span class="topcoat-toggle__track"></span><span>覆盖已存在文件</span></label></div>' +
        '  </div>' +
        '  <div class="flex"><button class="topcoat-button--cta" id="taskCreate">创建任务</button><span class="small muted" id="taskCreateHint"></span></div>' +
        '</div>' +
        '<div class="section topcoat-card">' +
        '  <div class="section__head"><h2>任务列表</h2><div class="flex"><label class="small muted">状态</label><select class="topcoat-select" id="taskFilter" style="width:130px"><option value="">全部</option><option value="running">运行中</option><option value="pending">排队中</option><option value="paused">已暂停</option><option value="done">已完成</option><option value="failed">失败</option><option value="canceled">已取消</option></select></div></div>' +
        '  <div class="table-wrap"><table class="topcoat-table"><thead><tr><th>任务</th><th>进度</th><th>状态</th><th>速度</th><th>创建时间</th><th style="text-align:right">操作</th></tr></thead><tbody id="taskRows"></tbody></table></div>' +
        '</div>';

      const statsEl = root.querySelector('#taskStats');
      const rows = root.querySelector('#taskRows');
      const filter = root.querySelector('#taskFilter');
      const sourceInput = root.querySelector('#taskSource');
      const targetInput = root.querySelector('#taskTarget');
      const overwriteInput = root.querySelector('#taskOverwrite');
      const createButton = root.querySelector('#taskCreate');
      const createHint = root.querySelector('#taskCreateHint');
      let timer = null;
      let disposed = false;

      function renderStats(stats) {
        stats = stats || {};
        const cards = [
          { label: '任务总数', value: stats.total || 0, sub: '已完成 ' + (stats.done || 0) + ' · 失败 ' + (stats.failed || 0) },
          { label: '运行中', value: stats.running || 0, sub: '排队 ' + (stats.pending || 0) + ' · 暂停 ' + (stats.paused || 0) },
          { label: '实时速度', value: ui.formatSpeed(stats.speed || 0), sub: '累计传输 ' + ui.formatBytes(stats.transferred || 0) },
          { label: '失败', value: stats.failed || 0, sub: '已取消 ' + (stats.canceled || 0) }
        ];
        statsEl.innerHTML = cards.map(function (card) {
          return '<div class="topcoat-card stat-card"><div class="stat-card__label">' + ui.escapeHtml(card.label) + '</div>' +
            '<div class="stat-card__value">' + ui.escapeHtml(String(card.value)) + '</div>' +
            '<div class="stat-card__sub">' + ui.escapeHtml(card.sub) + '</div></div>';
        }).join('');
      }

      function taskRow(task) {
        const progress = Math.max(0, Math.min(100, Number(task.progress) || 0));
        const progressType = task.status === 'failed' || task.status === 'canceled' ? 'danger' : task.status === 'done' ? 'success' : '';
        const actions = [];
        if (task.status === 'running' || task.status === 'pending') actions.push({ action: 'pause', label: '暂停' });
        if (task.status === 'paused') actions.push({ action: 'resume', label: '继续' });
        if (task.status === 'running' || task.status === 'pending' || task.status === 'paused') actions.push({ action: 'cancel', label: '取消' });
        if (task.status === 'done' || task.status === 'failed' || task.status === 'canceled') actions.push({ action: 'remove', label: '删除' });
        return '<tr data-id="' + ui.escapeHtml(task.id) + '">' +
          '<td><strong>' + ui.escapeHtml(task.name || task.id) + '</strong>' +
          '<div class="small muted mono truncate" title="' + ui.escapeHtml(task.source + ' → ' + task.target) + '">' + ui.escapeHtml(task.source) + ' → ' + ui.escapeHtml(task.target) + '</div>' +
          (task.error ? '<div class="topcoat-error">' + ui.escapeHtml(task.error) + '</div>' : '') + '</td>' +
          '<td class="task-progress"><div class="task-progress__meta"><span>' + ui.formatBytes(task.transferred || 0) + ' / ' + ui.formatBytes(task.total || 0) + '</span><span>' + progress.toFixed(1) + '%</span></div>' + ui.progress(progress, progressType) + '</td>' +
          '<td>' + ui.statusBadge(task.status) + '</td>' +
          '<td class="small">' + (task.status === 'running' ? ui.formatSpeed(task.speed || 0) : '<span class="muted">-</span>') + '</td>' +
          '<td class="small muted">' + ui.escapeHtml(ui.formatTime(task.created_at)) + '</td>' +
          '<td><div class="table-actions">' + actions.map(function (item) {
            return '<button class="topcoat-button topcoat-button--small" data-action="' + item.action + '" data-id="' + ui.escapeHtml(task.id) + '">' + item.label + '</button>';
          }).join('') + '</div></td></tr>';
      }

      async function load() {
        try {
          const status = filter.value;
          const query = '/api/tasks?limit=200' + (status ? '&status=' + encodeURIComponent(status) : '');
          const data = await api.get(query, { cacheTtl: 0 });
          if (disposed) return;
          renderStats(data.stats);
          const items = data.items || [];
          rows.innerHTML = items.length ? items.map(taskRow).join('') : '<tr><td colspan="6"><div class="empty-state"><div class="empty-state__icon">⇅</div><div>暂无任务</div></div></td></tr>';
        } catch (err) {
          if (!disposed) rows.innerHTML = '<tr><td colspan="6" class="topcoat-empty">' + ui.escapeHtml(err.message) + '</td></tr>';
        }
      }

      rows.addEventListener('click', async function (event) {
        const button = event.target.closest('button[data-action]');
        if (!button) return;
        const id = button.dataset.id;
        const action = button.dataset.action;
        const base = '/api/tasks/' + encodeURIComponent(id);
        try {
          if (action === 'pause') { await api.post(base + '/pause', {}); ui.toast('任务已暂停', 'success'); }
          if (action === 'resume') { await api.post(base + '/resume', {}); ui.toast('任务已继续', 'success'); }
          if (action === 'cancel') {
            const yes = await ui.confirm('取消任务后不可恢复，确定继续？', { danger: true, confirmText: '取消任务' });
            if (!yes) return;
            await api.post(base + '/cancel', {});
            ui.toast('任务已取消', 'success');
          }
          if (action === 'remove') {
            const yes = await ui.confirm('删除任务记录？', { danger: true, confirmText: '删除' });
            if (!yes) return;
            await api.del(base);
            ui.toast('任务记录已删除', 'success');
          }
          load();
        } catch (err) { ui.toast(err.message, 'error'); }
      });

      createButton.addEventListener('click', async function () {
        const source = sourceInput.value.trim();
        const target = targetInput.value.trim();
        if (!source || !target) { ui.toast('请填写源路径和目标路径', 'warning'); return; }
        createButton.disabled = true;
        createHint.textContent = '正在创建…';
        try {
          const task = await api.post('/api/tasks', { source: source, target: target, overwrite: overwriteInput.checked });
          ui.toast('任务已创建', 'success');
          sourceInput.value = '';
          targetInput.value = '';
          createHint.textContent = '任务 ' + (task.name || task.id) + ' 已进入队列';
          load();
        } catch (err) {
          ui.toast(err.message, 'error');
          createHint.textContent = '';
        } finally {
          createButton.disabled = false;
        }
      });

      root.querySelector('#taskReload').addEventListener('click', load);
      root.querySelector('#taskClear').addEventListener('click', async function () {
        const yes = await ui.confirm('清理所有已完成、失败和已取消的任务记录？', { danger: true, confirmText: '清理' });
        if (!yes) return;
        try {
          const result = await api.del('/api/tasks/finished');
          ui.toast('已清理 ' + (result.removed || 0) + ' 条记录', 'success');
          load();
        } catch (err) { ui.toast(err.message, 'error'); }
      });
      filter.addEventListener('change', load);
      load();
      timer = setInterval(load, 2000);

      return { destroy: function () { disposed = true; clearInterval(timer); } };
    }
  };
})();

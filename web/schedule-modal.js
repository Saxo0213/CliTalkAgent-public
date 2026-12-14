(function (global) {
  "use strict";

  let deps = null;
  let filter = "active";
  let managerList = null;
  let filterButton = null;
  let mutationPending = false;

  function filteredSchedules() {
    return deps.getSchedules().filter(schedule => filter === "all" ||
      (schedule.status || "active") === filter);
  }

  function managerTitle() {
    return `排程（${filteredSchedules().length}/${deps.getSchedules().length}）`;
  }

  function refreshManager() {
    filterButton.textContent = {archived:"封存",all:"全部",active:"執行"}[filter];
    filterButton.setAttribute("aria-label", `排程篩選：${filterButton.textContent}，點擊切換`);
    renderScheduleRows(managerList);
    if (managerList.isConnected) deps.setModalTitle(managerTitle());
  }

  function renderScheduleRows(container, options = {}) {
    const schedules = filteredSchedules().slice().reverse();
    const limit = options.limit || schedules.length;
    container.innerHTML = "";
    if (!schedules.length) {
      const empty = document.createElement("p");
      empty.className = "modal-empty";
      empty.textContent = "目前沒有排程";
      container.append(empty);
      return;
    }
    schedules.slice(0, limit).forEach((schedule) => {
      const row = document.createElement("article");
      row.className = `task-row task-${schedule.status || "active"} task-kind-schedule`;
      row.innerHTML = `<span class="task-title"></span><span class="task-meta"></span>`;
      row.querySelector(".task-title").textContent = schedule.title || schedule.id;
      row.querySelector(".task-meta").textContent = `${scheduleStatusLabel(schedule.status)} / ${scheduleIntervalLabel(schedule.intervalSeconds)}`;
      row.tabIndex = 0;
      row.setAttribute("role", "button");
      row.addEventListener("click", () => openScheduleDetail(schedule));
      row.addEventListener("keydown", event => {
        if (event.key === "Enter" || event.key === " ") {
          event.preventDefault();
          openScheduleDetail(schedule);
        }
      });
      container.append(row);
    });
  }

  function openScheduleManagerModal() {
    const body = document.createElement("div");
    body.className = "settings-stack";
    const actions = document.createElement("div");
    actions.className = "modal-actions";
    const create = document.createElement("button");
    create.type = "button";
    create.className = "primary";
    create.textContent = "新增排程";
    filterButton = document.createElement("button");
    filterButton.type = "button";
    filterButton.className = "schedule-filter";
    filterButton.addEventListener("click", () => {
      const states = ["archived", "all", "active"];
      filter = states[(states.indexOf(filter) + 1) % states.length];
      refreshManager();
    });
    actions.append(create, filterButton);
    const list = document.createElement("div");
    list.className = "modal-results schedule-modal-list";
    managerList = list;
    body.append(actions, list);
    create.addEventListener("click", openScheduleCreateModal);
    refreshManager();
    deps.showModal(managerTitle(), body);
  }

  function scheduleStatusLabel(status) {
    if (status === "paused") return "已暫停";
    if (status === "archived") return "已封存";
    if (status === "pending_review") return "待審查";
    return "啟用中";
  }

  function scheduleIntervalLabel(seconds) {
    const value = Number(seconds);
    if (!Number.isFinite(value) || value <= 0) return "手動";
    return `${value} 秒`;
  }

  function openScheduleDetail(schedule) {
    const body = document.createElement("div");
    body.className = "settings-stack";
    body.append(
      deps.settingsSection("排程", [
        ["標題", schedule.title || ""],
        ["狀態", scheduleStatusLabel(schedule.status)],
        ["間隔", scheduleIntervalLabel(schedule.intervalSeconds)],
        ["指令", schedule.instruction || ""],
      ]),
    );
    const actions = document.createElement("div");
    actions.className = "modal-actions";
    const active = document.createElement("button");
    active.type = "button";
    active.textContent = "啟用";
    const pause = document.createElement("button");
    pause.type = "button";
    pause.textContent = "暫停";
    const archive = document.createElement("button");
    archive.type = "button";
    archive.className = "danger";
    archive.textContent = "封存";
    actions.append(active, pause, archive);
    body.append(actions);
    const close = showScheduleChildModal(`排程：${schedule.title || schedule.id}`, body, true);
    active.addEventListener("click", () => setScheduleStatus(schedule.id, "active", close));
    pause.addEventListener("click", () => setScheduleStatus(schedule.id, "paused", close));
    archive.addEventListener("click", () => setScheduleStatus(schedule.id, "archived", close));
  }

  function showScheduleChildModal(title, content, fitContent = false) {
    const previousFocus = document.activeElement;
    const dialog = document.createElement("dialog");
    dialog.className = `generic-modal schedule-child-modal${fitContent ? " schedule-detail-modal" : ""}`;
    dialog.setAttribute("aria-label", title);
    const head = document.createElement("header");
    head.className = "generic-modal-head";
    const heading = document.createElement("h2");
    heading.textContent = title;
    const closeButton = document.createElement("button");
    closeButton.type = "button";
    closeButton.className = "schedule-child-close";
    closeButton.textContent = "×";
    closeButton.setAttribute("aria-label", "關閉並返回排程清單");
    head.append(heading, closeButton);
    const body = document.createElement("div");
    body.className = "generic-modal-body";
    body.append(content);
    dialog.append(head, body);
    const close = () => { if (dialog.isConnected) dialog.close(); };
    closeButton.addEventListener("click", close);
    dialog.addEventListener("keydown", event => event.stopPropagation());
    dialog.addEventListener("close", () => {
      dialog.remove();
      const target = previousFocus?.isConnected ? previousFocus : filterButton;
      if (target?.isConnected) target.focus();
    });
    document.body.append(dialog);
    dialog.showModal();
    return close;
  }

  async function mutateSchedule(command, successMessage, close) {
    if (mutationPending) return;
    mutationPending = true;
    try {
      const response = await deps.command(command);
      if (!response.ok) {
        deps.toast(response.error || "排程更新失敗", "err");
        return;
      }
      close();
      deps.toast(successMessage, "ok");
      try {
        await deps.loadAll();
        refreshManager();
        if (managerList.isConnected) filterButton.focus();
      } catch (error) {
        deps.toast(`操作已完成，但排程清單刷新失敗：${error.message || "請重新開啟排程"}`, "err");
      }
    } catch (error) {
      deps.toast(error.message || "排程更新失敗", "err");
    } finally {
      mutationPending = false;
    }
  }

  function setScheduleStatus(scheduleId, status, close) {
    return mutateSchedule({kind:"schedule.status",id:scheduleId,payload:{status}}, "排程狀態已更新", close);
  }

  function openScheduleCreateModal() {
    const body = document.createElement("div");
    body.className = "settings-stack";
    const title = document.createElement("input");
    title.className = "modal-input";
    const instruction = document.createElement("textarea");
    instruction.className = "persona-editor";
    const interval = document.createElement("input");
    interval.className = "modal-input";
    interval.type = "number";
    interval.min = "60";
    interval.step = "60";
    interval.value = "3600";
    body.append(deps.makeField("標題", title), deps.makeField("指令", instruction), deps.makeField("間隔秒數", interval));
    const actions = document.createElement("div");
    actions.className = "modal-actions";
    const create = document.createElement("button");
    create.type = "button";
    create.className = "primary";
    create.textContent = "建立";
    actions.append(create);
    body.append(actions);
    const close = showScheduleChildModal("新增排程", body);
    create.addEventListener("click", () => mutateSchedule({
        kind: "schedule.create",
        payload: {
          butlerId: "butler_default",
          title: title.value,
          instruction: instruction.value,
          intervalSeconds: Number(interval.value) || undefined,
        },
      }, "排程已建立", close));
  }

  function open(ctx) {
    deps = ctx;
    filter = "active";
    openScheduleManagerModal();
  }

  global.CLItalkScheduleModal = {
    open,
  };
})(typeof window !== "undefined" ? window : this);

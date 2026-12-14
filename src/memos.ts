import { listen } from "@tauri-apps/api/event";
import {
  MEMOS_CHANGED_EVENT,
  addMemo,
  copyText,
  createMemoItem,
  loadMemos,
  setMemosCompleted,
  showCompleteUndoBar,
  showUndoBar,
  type MemoItem,
  type MemoItemEvents,
} from "./memos-shared";

const listEl = () => document.querySelector<HTMLElement>("#memos-list");
const countEl = () => document.querySelector<HTMLElement>("#memos-count");
const inputEl = () => document.querySelector<HTMLTextAreaElement>("#memo-input");
const submitBtn = () => document.querySelector<HTMLButtonElement>("#memo-submit");
const batchToggleBtn = () => document.querySelector<HTMLButtonElement>("#memos-batch-toggle");
const bulkBarEl = () => document.querySelector<HTMLElement>("#memos-bulk-bar");
const selectAllBtn = () => document.querySelector<HTMLButtonElement>("#memos-select-all");
const selectLabelEl = () => document.querySelector<HTMLElement>("#memos-select-label");
const completeBtn = () => document.querySelector<HTMLButtonElement>("#memos-complete");

/** 已完成区是否展开。面板是短命浮窗，这个状态不值得持久化。 */
let showCompleted = false;
/** 折叠切换要重渲染，但手上只有一份最新数据，留着复用。 */
let currentMemos: MemoItem[] = [];
/** 托盘小窗默认单击复制；按需进入批量选择模式，方便全选或挑几条一键完结。 */
let batchMode = false;
let completing = false;
const selectedIds = new Set<string>();

const INDICATOR_CHECK_SVG = `
  <svg width="8" height="8" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="3.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
    <polyline points="20 6 9 17 4 12" />
  </svg>
`;

const INDICATOR_DASH_SVG = `
  <svg width="8" height="8" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="3.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
    <line x1="5" y1="12" x2="19" y2="12" />
  </svg>
`;

const EMPTY_STATE = `
  <div class="empty-state">
    <svg class="empty-icon" width="28" height="28" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
      <path d="M16 4h2a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h2" />
      <rect x="8" y="2" width="8" height="4" rx="1" ry="1" />
      <path d="m9 14 2 2 4-4" />
    </svg>
    <div class="empty-title">暂无待办事项</div>
    <div class="empty-desc">听写时开启置顶，内容将自动收入</div>
  </div>
`;

function activeMemos(): MemoItem[] {
  return currentMemos.filter((memo) => !memo.completed);
}

function pruneSelection(active: MemoItem[]) {
  const valid = new Set(active.map((memo) => memo.id));
  for (const id of Array.from(selectedIds)) {
    if (!valid.has(id)) selectedIds.delete(id);
  }
  if (active.length === 0) {
    batchMode = false;
    selectedIds.clear();
  }
}

function exitBatchMode() {
  if (!batchMode && selectedIds.size === 0) return;
  batchMode = false;
  selectedIds.clear();
  renderMemos(currentMemos);
}

function toggleBatchMode() {
  if (batchMode) {
    exitBatchMode();
    return;
  }
  if (activeMemos().length === 0) return;
  batchMode = true;
  selectedIds.clear();
  renderMemos(currentMemos);
}

function toggleSelect(id: string) {
  if (selectedIds.has(id)) selectedIds.delete(id);
  else selectedIds.add(id);
  renderMemos(currentMemos);
}

function toggleSelectAll() {
  const active = activeMemos();
  if (active.length === 0) return;
  const allSelected = active.every((memo) => selectedIds.has(memo.id));
  if (allSelected) {
    selectedIds.clear();
  } else {
    for (const memo of active) selectedIds.add(memo.id);
  }
  renderMemos(currentMemos);
}

async function completeSelected() {
  if (completing) return;
  const active = activeMemos();
  const ids = active.filter((memo) => selectedIds.has(memo.id)).map((memo) => memo.id);
  if (ids.length === 0) return;

  completing = true;
  renderMemos(currentMemos);
  try {
    const updated = await setMemosCompleted(ids, true);
    batchMode = false;
    selectedIds.clear();
    completing = false;
    renderMemos(updated);
    showCompleteUndoBar(ids, (restored) => renderMemos(restored));
  } catch (err) {
    console.error("batch complete memos failed", err);
    completing = false;
    renderMemos(currentMemos);
  }
}

/**
 * 已完成区。做过的条目不是垃圾，只是不该继续占着待办的位置，
 * 所以折叠保留而不是清掉。
 */
function completedToggle(count: number): HTMLElement {
  const toggle = document.createElement("button");
  toggle.type = "button";
  toggle.className = `completed-toggle${showCompleted ? " open" : ""}`;
  toggle.innerHTML = `
    <svg class="chevron" width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
      <polyline points="9 18 15 12 9 6" />
    </svg>
    <span>已完成 ${count}</span>
  `;
  toggle.addEventListener("click", () => {
    showCompleted = !showCompleted;
    renderMemos(currentMemos);
  });
  return toggle;
}

function renderBatchControls(active: MemoItem[]) {
  const toggle = batchToggleBtn();
  if (toggle) {
    toggle.hidden = active.length === 0;
    toggle.classList.toggle("active", batchMode);
    toggle.title = batchMode ? "退出批量选择" : "批量选择待办";
    const span = toggle.querySelector("span");
    if (span) span.textContent = batchMode ? "取消" : "批量";
  }

  const bulkBar = bulkBarEl();
  if (bulkBar) {
    bulkBar.hidden = !batchMode || active.length === 0;
  }

  const selectedCount = active.filter((memo) => selectedIds.has(memo.id)).length;
  const allSelected = active.length > 0 && selectedCount === active.length;
  const partialSelected = selectedCount > 0 && selectedCount < active.length;

  const selectBtn = selectAllBtn();
  if (selectBtn) {
    const state = allSelected ? "all" : partialSelected ? "partial" : "none";
    selectBtn.dataset.state = state;
    selectBtn.setAttribute(
      "aria-checked",
      allSelected ? "true" : partialSelected ? "mixed" : "false",
    );
    selectBtn.title = allSelected ? "取消全选" : "全选未完成待办";
    const indicator = selectBtn.querySelector<HTMLElement>(".select-indicator");
    if (indicator) {
      indicator.innerHTML =
        state === "all" ? INDICATOR_CHECK_SVG : state === "partial" ? INDICATOR_DASH_SVG : "";
    }
  }

  const selectLabel = selectLabelEl();
  if (selectLabel) {
    if (allSelected) selectLabel.textContent = `已全选 ${active.length} 项`;
    else if (partialSelected) selectLabel.textContent = `已选 ${selectedCount}/${active.length}`;
    else selectLabel.textContent = "全选";
  }

  const doneBtn = completeBtn();
  if (doneBtn) {
    const hasSelected = selectedCount > 0;
    doneBtn.disabled = !hasSelected || completing;
    doneBtn.classList.toggle("active", hasSelected);
    doneBtn.title = hasSelected
      ? allSelected
        ? "将全部未完成待办标为已完成"
        : "将选中的待办标为已完成"
      : "选择待办后批量标为已完成";
    const span = doneBtn.querySelector("span");
    if (span) {
      if (!hasSelected) span.textContent = "完成";
      else if (allSelected) span.textContent = `完成全部 ${selectedCount}`;
      else span.textContent = `完成 ${selectedCount} 项`;
    }
  }
}

function renderMemos(memos: MemoItem[]) {
  const container = listEl();
  if (!container) return;
  currentMemos = memos;

  const active = memos.filter((memo) => !memo.completed);
  const completed = memos.filter((memo) => memo.completed);
  pruneSelection(active);

  const countBadge = countEl();
  if (countBadge) {
    countBadge.textContent = String(active.length);
    countBadge.classList.toggle("zero", active.length === 0);
  }

  renderBatchControls(active);

  if (memos.length === 0) {
    container.innerHTML = EMPTY_STATE;
    return;
  }

  const baseEvents: MemoItemEvents = {
    onUpdated: (updated: MemoItem[]) => renderMemos(updated),
    onDeleted: (memo: MemoItem) => showUndoBar(memo, (updated) => renderMemos(updated)),
  };

  if (batchMode) {
    baseEvents.onRowClick = (memo: MemoItem, element: HTMLElement) => {
      if (memo.completed) {
        void copyText(memo.text, element);
        return;
      }
      toggleSelect(memo.id);
    };
  }

  container.innerHTML = "";
  for (const memo of active) {
    container.appendChild(
      createMemoItem(memo, {
        ...baseEvents,
        selected: batchMode && selectedIds.has(memo.id),
      }),
    );
  }

  if (completed.length > 0) {
    container.appendChild(completedToggle(completed.length));
    if (showCompleted) {
      for (const memo of completed) {
        container.appendChild(createMemoItem(memo, baseEvents));
      }
    }
  }
}

async function refresh() {
  renderMemos(await loadMemos());
}

/** 输入框会随内容长高，最多到 CSS 里的 max-height，再高就内部滚动。 */
function autoGrow() {
  const input = inputEl();
  if (!input) return;
  input.style.height = "auto";
  input.style.height = `${Math.min(input.scrollHeight, 96)}px`;
}

function syncSubmitState() {
  const button = submitBtn();
  if (button) button.disabled = !inputEl()?.value.trim();
}

function resetComposer() {
  const input = inputEl();
  if (input) input.value = "";
  autoGrow();
  syncSubmitState();
}

/**
 * 提交输入框内容，整段作为一条待办——包括里面所有的换行。
 * 成功才清空，失败时保留原文让用户能重试。
 */
async function submitInput() {
  const input = inputEl();
  const text = input?.value.trim();
  if (!input || !text) return;
  try {
    await addMemo(text, "manual");
    resetComposer();
    await refresh();
  } catch (err) {
    console.error("add memo failed", err);
  }
  input.focus();
}

window.addEventListener("DOMContentLoaded", async () => {
  const input = inputEl();
  // 粘贴一律走浏览器默认行为，内容落在输入框里由用户过目、编辑、再回车。
  // 曾经在这里拦截多行粘贴并直接入库，用户根本没机会看到自己粘了什么。
  input?.addEventListener("input", () => {
    syncSubmitState();
    autoGrow();
  });
  input?.addEventListener("keydown", (event) => {
    // 回车提交，Shift+回车换行。
    if (event.key === "Enter" && !event.shiftKey && !event.isComposing) {
      event.preventDefault();
      void submitInput();
    } else if (event.key === "Escape") {
      if (input.value) resetComposer();
      else if (batchMode) exitBatchMode();
    }
  });
  submitBtn()?.addEventListener("click", () => void submitInput());
  batchToggleBtn()?.addEventListener("click", () => toggleBatchMode());
  selectAllBtn()?.addEventListener("click", () => toggleSelectAll());
  completeBtn()?.addEventListener("click", () => void completeSelected());

  document.addEventListener("keydown", (event) => {
    if (!batchMode) return;
    if (event.target instanceof HTMLTextAreaElement || event.target instanceof HTMLInputElement) {
      return;
    }
    if ((event.metaKey || event.ctrlKey) && !event.altKey && !event.shiftKey && event.key.toLowerCase() === "a") {
      const active = activeMemos();
      if (active.length === 0) return;
      event.preventDefault();
      for (const memo of active) selectedIds.add(memo.id);
      renderMemos(currentMemos);
    } else if (event.key === "Escape") {
      exitBatchMode();
    }
  });

  // 面板是点托盘弹出的，打开就能直接敲字；失焦收起后退出批量态，下次打开回到默认单击复制。
  window.addEventListener("focus", () => {
    if (!batchMode) inputEl()?.focus();
  });
  window.addEventListener("blur", () => {
    exitBatchMode();
  });

  await refresh();
  autoGrow();
  syncSubmitState();

  await listen<MemoItem[]>(MEMOS_CHANGED_EVENT, (event) => {
    renderMemos(event.payload);
  });
});

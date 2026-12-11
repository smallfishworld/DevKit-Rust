<script setup lang="ts">
/**
 * Beyond Compare 风格多会话工作台（Multi-Session Tab Workbench）：
 * - 顶部会话标签栏：支持同时打开多个文本/十六进制/文件夹/三向合并会话，互不丢失状态
 * - 文件夹对比中双击差异文件 → 自动新建并切换到子对比标签页（关闭后无缝回到文件夹视图）
 * - 面板级拖放文件/目录 → 自动新建或复用对应会话并立即对比
 */
import { computed, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { usePanelMessage } from '@renderer/composables/panelOverlays'
import { useNativeFileDrop } from '@renderer/composables/useNativeFileDrop'
import { Close, Document, Files, FolderOpened, Operation, Plus } from '@element-plus/icons-vue'
import TextCompareView from '../components/diff/TextCompareView.vue'
import HexCompareView from '../components/diff/HexCompareView.vue'
import FolderCompareView from '../components/diff/FolderCompareView.vue'
import TextMergeView from '../components/diff/TextMergeView.vue'
import { useDiff } from '../composables/useDiff'

const ElMessage = usePanelMessage()
const { t } = useI18n()

type Mode = 'text' | 'hex' | 'folder' | 'merge'

interface DiffSessionTab {
  id: string
  mode: Mode
  title: string
  pendingFile?: { left: string; right: string; hex: boolean; seq: number } | null
  pendingDir?: { left: string; right: string; seq: number } | null
}

let tabSeq = 1
let pendingSeq = 1

function baseName(p: string): string {
  if (!p) return ''
  const clean = p.replace(/[\\/]+$/, '')
  return clean.slice(Math.max(clean.lastIndexOf('/'), clean.lastIndexOf('\\')) + 1) || p
}

function defaultTitle(mode: Mode): string {
  if (mode === 'text') return t('diffShell.text')
  if (mode === 'hex') return t('diffShell.hex')
  if (mode === 'folder') return t('diffShell.folder')
  return t('diffShell.merge')
}

const tabs = ref<DiffSessionTab[]>([
  { id: 'tab-1', mode: 'text', title: '' }
])
const activeId = ref<string>('tab-1')

const activeTab = computed(() => tabs.value.find((x) => x.id === activeId.value) ?? tabs.value[0])

const modes = computed<{ value: Mode; label: string }[]>(() => [
  { value: 'text', label: t('diffShell.text') },
  { value: 'hex', label: t('diffShell.hex') },
  { value: 'folder', label: t('diffShell.folder') },
  { value: 'merge', label: t('diffShell.merge') }
])

function createTab(
  mode: Mode,
  opts?: {
    title?: string
    pendingFile?: { left: string; right: string; hex: boolean; seq: number }
    pendingDir?: { left: string; right: string; seq: number }
  }
): void {
  const id = `tab-${++tabSeq}`
  tabs.value.push({
    id,
    mode,
    title: opts?.title ?? '',
    pendingFile: opts?.pendingFile ?? null,
    pendingDir: opts?.pendingDir ?? null
  })
  activeId.value = id
}

function closeTab(id: string): void {
  if (tabs.value.length <= 1) return
  const idx = tabs.value.findIndex((x) => x.id === id)
  if (idx < 0) return
  tabs.value.splice(idx, 1)
  if (activeId.value === id) {
    const next = tabs.value[Math.min(idx, tabs.value.length - 1)]
    activeId.value = next.id
  }
}

function switchCurrentMode(mode: Mode): void {
  const cur = activeTab.value
  if (!cur) return
  cur.mode = mode
  cur.title = ''
}

function onCompareFileFromFolder(left: string, right: string, hex: boolean): void {
  const label = baseName(left) === baseName(right)
    ? baseName(left)
    : `${baseName(left)} ⇄ ${baseName(right)}`
  createTab(hex ? 'hex' : 'text', {
    title: label,
    pendingFile: { left, right, hex, seq: ++pendingSeq }
  })
}

function onUpdateTabTitle(tabId: string, title: string): void {
  const target = tabs.value.find((x) => x.id === tabId)
  if (target) target.title = title
}

// ---------- 拖放：拖文件/目录到面板 → 自动切模式或新建会话 ----------
const { statPath } = useDiff()
const diffRootRef = ref<HTMLElement | null>(null)
const dropOver = ref(false)

async function handleDroppedPaths(paths: string[], dropX?: number): Promise<void> {
  if (paths.length === 0) return
  const st = await statPath(paths[0])
  if (!st.ok) {
    ElMessage.warning(t('diffShell.inaccessible'))
    return
  }
  const cur = activeTab.value
  const isRightHalf =
    typeof dropX === 'number' && diffRootRef.value
      ? dropX > diffRootRef.value.getBoundingClientRect().left + diffRootRef.value.getBoundingClientRect().width / 2
      : false

  if (st.isDir) {
    const dirPayload =
      paths.length > 1
        ? { left: paths[0], right: paths[1], seq: ++pendingSeq }
        : isRightHalf
          ? { left: '', right: paths[0], seq: ++pendingSeq }
          : { left: paths[0], right: '', seq: ++pendingSeq }
    if (cur && cur.mode === 'folder') {
      cur.pendingDir = dirPayload
    } else {
      createTab('folder', { title: baseName(paths[0]), pendingDir: dirPayload })
    }
  } else if (paths.length > 1) {
    const filePayload = { left: paths[0], right: paths[1], hex: cur?.mode === 'hex', seq: ++pendingSeq }
    if (cur && (cur.mode === 'text' || cur.mode === 'hex')) {
      cur.pendingFile = filePayload
    } else {
      createTab('text', { title: `${baseName(paths[0])} ⇄ ${baseName(paths[1])}`, pendingFile: filePayload })
    }
  } else if (cur && (cur.mode === 'text' || cur.mode === 'hex')) {
    cur.pendingFile = isRightHalf
      ? { left: '', right: paths[0], hex: cur.mode === 'hex', seq: ++pendingSeq }
      : { left: paths[0], right: '', hex: cur.mode === 'hex', seq: ++pendingSeq }
  } else {
    createTab('text', {
      title: baseName(paths[0]),
      pendingFile: { left: paths[0], right: '', hex: false, seq: ++pendingSeq }
    })
  }
}

useNativeFileDrop(diffRootRef, {
  onOver: (over) => {
    dropOver.value = over
  },
  onDrop: (paths, ev) => handleDroppedPaths(paths.slice(0, 2), ev.x)
})

async function onPanelDrop(e: DragEvent): Promise<void> {
  if (!e.dataTransfer || !Array.from(e.dataTransfer.types).includes('Files')) return
  e.preventDefault()
  dropOver.value = false
  const files = Array.from(e.dataTransfer.items).filter((i) => i.kind === 'file')
  const paths: string[] = []
  for (const it of files.slice(0, 2)) {
    const f = it.getAsFile()
    if (!f) continue
    try {
      const p = window.api.dragPath(f)
      if (p) paths.push(p)
    } catch {
      /* ignore */
    }
  }
  await handleDroppedPaths(paths, e.clientX)
}

function onPanelDragOver(e: DragEvent): void {
  if (!e.dataTransfer || !Array.from(e.dataTransfer.types).includes('Files')) return
  e.preventDefault()
  e.dataTransfer.dropEffect = 'copy'
  dropOver.value = true
}
</script>

<template>
  <div
    ref="diffRootRef"
    class="panel diff-panel bc-workbench"
    :class="{ 'drop-over': dropOver }"
    @dragover="onPanelDragOver"
    @dragleave="dropOver = false"
    @drop="onPanelDrop"
  >
    <!-- Beyond Compare 顶部会话标签栏 + 快速模式切换 -->
    <div class="bc-tabbar">
      <div class="bc-tabs">
        <div
          v-for="tab in tabs"
          :key="tab.id"
          class="bc-tab"
          :class="{ active: tab.id === activeId }"
          @click="activeId = tab.id"
        >
          <el-icon class="tab-ico">
            <Document v-if="tab.mode === 'text'" />
            <Operation v-else-if="tab.mode === 'hex'" />
            <FolderOpened v-else-if="tab.mode === 'folder'" />
            <Files v-else />
          </el-icon>
          <span class="tab-label">{{ tab.title || defaultTitle(tab.mode) }}</span>
          <span
            v-if="tabs.length > 1"
            class="tab-close"
            @click.stop="closeTab(tab.id)"
          >
            <el-icon><Close /></el-icon>
          </span>
        </div>
        <el-dropdown trigger="click" @command="(m: Mode) => createTab(m)">
          <button class="bc-tab-add" :title="t('diffUi.newSessionTab')">
            <el-icon><Plus /></el-icon>
          </button>
          <template #dropdown>
            <el-dropdown-menu>
              <el-dropdown-item command="text">{{ t('diffShell.text') }}</el-dropdown-item>
              <el-dropdown-item command="hex">{{ t('diffShell.hex') }}</el-dropdown-item>
              <el-dropdown-item command="folder">{{ t('diffShell.folder') }}</el-dropdown-item>
              <el-dropdown-item command="merge">{{ t('diffShell.merge') }}</el-dropdown-item>
            </el-dropdown-menu>
          </template>
        </el-dropdown>
      </div>

      <!-- 兼容快速模式切换（同时保留 .mode-switch 便于肌肉记忆与自动化操作） -->
      <el-radio-group
        :model-value="activeTab?.mode"
        size="small"
        class="mode-switch"
        @update:model-value="(m: unknown) => switchCurrentMode(m as Mode)"
      >
        <el-radio-button v-for="m in modes" :key="m.value" :value="m.value">{{ m.label }}</el-radio-button>
      </el-radio-group>
    </div>

    <!-- 会话内容区（KeepAlive 保活各标签页状态，切换零重算） -->
    <div class="view-host">
      <div
        v-for="tab in tabs"
        v-show="tab.id === activeId"
        :key="tab.id"
        class="tab-pane"
      >
        <TextCompareView
          v-if="tab.mode === 'text'"
          :pending="tab.pendingFile"
          :active="tab.id === activeId"
          @update-title="(title: string) => onUpdateTabTitle(tab.id, title)"
        />
        <HexCompareView
          v-else-if="tab.mode === 'hex'"
          :pending="tab.pendingFile"
          @update-title="(title: string) => onUpdateTabTitle(tab.id, title)"
        />
        <FolderCompareView
          v-else-if="tab.mode === 'folder'"
          :pending="tab.pendingDir"
          @compare-file="onCompareFileFromFolder"
          @update-title="(title: string) => onUpdateTabTitle(tab.id, title)"
        />
        <TextMergeView v-else />
      </div>
    </div>
  </div>
</template>

<style scoped>
.bc-workbench {
  display: flex;
  flex-direction: column;
  height: 100%;
  min-height: 0;
  padding: 0;
  overflow: hidden;
  background: var(--el-bg-color-page);
}
.bc-tabbar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  padding: 6px 12px 0;
  background: var(--el-fill-color-darker);
  border-bottom: 1px solid var(--el-border-color-lighter);
  flex-shrink: 0;
}
.bc-tabs {
  display: flex;
  align-items: center;
  gap: 4px;
  overflow-x: auto;
  overflow-y: hidden;
  scrollbar-width: none;
  min-width: 0;
}
.bc-tabs::-webkit-scrollbar {
  display: none;
}
.bc-tab {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  height: 30px;
  padding: 0 12px;
  font-size: 12px;
  font-weight: 500;
  color: var(--el-text-color-secondary);
  background: transparent;
  border: 1px solid transparent;
  border-bottom: none;
  border-radius: 7px 7px 0 0;
  cursor: pointer;
  user-select: none;
  max-width: 220px;
  transition: background-color 0.14s ease, color 0.14s ease;
}
.bc-tab:hover {
  color: var(--el-text-color-primary);
  background: rgba(255, 255, 255, 0.04);
}
.bc-tab.active {
  color: var(--el-text-color-primary);
  background: var(--el-bg-color-page);
  border-color: var(--el-border-color-lighter);
  box-shadow: inset 0 2px 0 var(--el-color-primary);
}
.mode-switch {
  margin-bottom: 6px;
}
.tab-ico {
  font-size: 13px;
  flex-shrink: 0;
}
.tab-label {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.tab-close {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 15px;
  height: 15px;
  border-radius: 3px;
  opacity: 0.65;
}
.tab-close:hover {
  opacity: 1;
  background: var(--el-fill-color-dark);
}
.bc-tab-add {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 24px;
  height: 24px;
  margin-left: 2px;
  margin-bottom: 2px;
  border: none;
  border-radius: 4px;
  background: transparent;
  color: var(--el-text-color-secondary);
  cursor: pointer;
}
.bc-tab-add:hover {
  background: var(--el-fill-color-light);
  color: var(--el-text-color-primary);
}
.mode-switch {
  flex-shrink: 0;
  margin-bottom: 3px;
}
.view-host {
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: column;
  overflow: hidden;
}
.tab-pane {
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: column;
  overflow: hidden;
}
</style>

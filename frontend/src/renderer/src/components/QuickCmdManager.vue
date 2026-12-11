<script setup lang="ts">
/**
 * 终端快捷命令（宏）管理组件：串口助手 / SSH 终端共用
 * 左侧列表 + 无弹窗录制 + 多步骤编辑（命令 / 延时 / 按键）
 * 宏库与录制状态为全局共享（composables/useTermMacros）
 */
import { computed, nextTick, onMounted, onUnmounted, reactive, ref, watch, watchEffect } from 'vue'
import { usePanelMessage } from '@renderer/composables/panelOverlays'
import { usePanelDocument } from '@renderer/composables/usePanelWindow'
import {
  ArrowRight,
  Close,
  CopyDocument,
  Delete,
  Download,
  EditPen,
  FolderAdd,
  MoreFilled,
  Plus,
  Search,
  Timer,
  Upload,
  VideoCamera,
  VideoPlay
} from '@element-plus/icons-vue'
import type { QuickCmd, QuickCmdStep, PluginActionReference, PluginMacroAction } from '../../../shared/term-macro'
import { TERM_KEYS, keyName, stepPreview, resolveDropInsertion, validatePlayback } from '../../../shared/term-macro'
import { useTermMacros } from '../composables/useTermMacros'
import { pluginActionKey } from './plugin-config-form'
import {
  QUICK_CMD_ICON_PRESETS,
  compressIconFileToDataUrl,
  resolveQuickCmdIcon
} from './quick-cmd-icons'
import { useI18n } from 'vue-i18n'

const ElMessage = usePanelMessage()
const { t } = useI18n()
const ownerDocument = usePanelDocument()

const props = defineProps<{
  /** 未连接时点击宏只提示不执行 */
  enabled: boolean
  /** 面板注入的步骤执行器（串口 / SSH / 本地终端写法不同） */
  writer: (st: QuickCmdStep) => Promise<void> | void
  getConnectionGeneration?: () => number
  runPluginAction?: (action: PluginActionReference) => Promise<void>
  getPluginActions?: () => Promise<{ actions: PluginMacroAction[]; error?: string }>
  pluginConfigVersion?: number
  /** 空提示文案 */
  emptyHint?: string
}>()

const emit = defineEmits<{
  (e: 'request-plugin-config'): void
}>()

const {
  quickCmds,
  groups,
  recording,
  playing,
  recordedCount,
  loadOnce,
  createGroup,
  renameGroup,
  removeGroup,
  reorderGroups,
  reorderCmds,
  toggleRecord,
  recordSend,
  saveCmd,
  removeCmd,
  copyCmd,
  moveToGroup,
  playCmd,
  exportCmds,
  importCmds
} = useTermMacros()

// ---------- 编辑弹窗 ----------
const cmdDlg = ref(false)
/** 正在编辑的宏索引；-1 = 新增 */
const cmdEditIdx = ref(-1)
const cmdDraft = reactive<QuickCmd>({ name: '', group: '', icon: '', steps: [] })
const iconPopoverOpen = ref(false)
const iconFileInputRef = ref<HTMLInputElement | null>(null)
const pluginActions = ref<PluginMacroAction[]>([])
const pluginConfigError = ref('')

const draftResolvedIcon = computed(() => resolveQuickCmdIcon(cmdDraft))

function selectPresetIcon(id: string): void {
  cmdDraft.icon = `preset:${id}`
  iconPopoverOpen.value = false
}

function resetDraftIcon(): void {
  cmdDraft.icon = ''
  iconPopoverOpen.value = false
}

function triggerIconUpload(): void {
  iconFileInputRef.value?.click()
}

async function onIconFileSelected(e: Event): Promise<void> {
  const input = e.target as HTMLInputElement
  const file = input.files?.[0]
  input.value = ''
  if (!file) return
  if (!/^image\/(png|svg\+xml|webp|x-icon|vnd\.microsoft\.icon|jpeg|gif)$/.test(file.type) && !/\.(png|svg|webp|ico|jpe?g|gif)$/i.test(file.name)) {
    ElMessage.warning(t('quickCmdUi.iconImportInvalid'))
    return
  }
  try {
    cmdDraft.icon = await compressIconFileToDataUrl(file)
    iconPopoverOpen.value = false
  } catch (err) {
    const code = err instanceof Error ? err.message : ''
    ElMessage.warning(
      code === 'FILE_TOO_LARGE' ? t('quickCmdUi.iconImportInvalid') : t('quickCmdUi.iconImportFailed')
    )
  }
}

async function refreshPluginActions(): Promise<void> {
  if (!props.getPluginActions) return
  try {
    const result = await props.getPluginActions()
    pluginActions.value = result.actions
    pluginConfigError.value = result.error || ''
  } catch (failure) {
    pluginActions.value = []
    pluginConfigError.value = failure instanceof Error ? failure.message : t('quickCmd.loadPluginsFailed')
  }
}
function selectedPluginAction(step: QuickCmdStep): string {
  return step.instanceId && step.actionId ? pluginActionKey(step.instanceId, step.actionId) : ''
}
function selectPluginAction(step: QuickCmdStep, key: string): void {
  const action = pluginActions.value.find(item => pluginActionKey(item.instanceId, item.actionId) === key)
  if (action) { step.instanceId = action.instanceId; step.actionId = action.actionId }
}
function pluginActionAvailable(step: QuickCmdStep): boolean {
  return pluginActions.value.some(item => item.instanceId === step.instanceId && item.actionId === step.actionId)
}
watch(() => props.pluginConfigVersion, () => { void refreshPluginActions() })

// ---------- 新建分组 ----------
const newGroupDlg = ref(false)
const newGroupName = ref('')

async function onNewGroup(): Promise<void> {
  const name = newGroupName.value.trim()
  if (!name) {
    ElMessage.warning(t('quickCmd.groupRequired'))
    return
  }
  const ok = await createGroup(name)
  if (!ok) {
    ElMessage.warning(t('quickCmd.groupExists', { name }))
    return
  }
  newGroupDlg.value = false
  newGroupName.value = ''
  ElMessage.success(t('quickCmd.groupCreated', { name }))
}

// ---------- 重命名分组 ----------
const renameDlg = ref(false)
const renameTarget = ref('') // 正在重命名的旧分组名
const renameCache = ref('')

function openRenameDlg(name: string): void {
  renameTarget.value = name
  renameCache.value = name
  renameDlg.value = true
}

async function onRename(): Promise<void> {
  const ok = await renameGroup(renameTarget.value, renameCache.value)
  if (!ok) {
    ElMessage.warning(t('quickCmd.invalidName'))
    return
  }
  renameDlg.value = false
  ElMessage.success(t('quickCmd.renamed'))
}

// ---------- 分组展示与按需筛选 ----------
/** 按需展开的筛选栏开关与关键词 */
const searchOpen = ref(false)
const searchQuery = ref('')
const searchInputRef = ref<HTMLInputElement | null>(null)

function toggleSearch(): void {
  if (searchOpen.value) {
    searchOpen.value = false
    searchQuery.value = ''
  } else {
    searchOpen.value = true
    void nextTick(() => searchInputRef.value?.focus())
  }
}
/** 已收起的分组名集合 */
const collapsed = ref(new Set<string>())
/** 带分组的展示结构：分组按声明顺序（支持拖动排序），未分组在后；已声明的空分组也展示 */
const grouped = computed(() => {
  const q = searchQuery.value.trim().toLowerCase()
  const matches = (cmd: QuickCmd): boolean => {
    if (!q) return true
    if (cmd.name.toLowerCase().includes(q)) return true
    if ((cmd.group ?? '').toLowerCase().includes(q)) return true
    return cmd.steps.some((st) => stepPreview(st).toLowerCase().includes(q))
  }

  const grps: { name: string; items: { idx: number; cmd: QuickCmd }[]; empty: boolean }[] = []
  const ungrouped: { idx: number; cmd: QuickCmd }[] = []
  const declared = new Set(groups.value.map((g) => g.trim()).filter(Boolean))
  // 分组顺序以声明列表为准；命令上出现但未声明的组名（导入旧数据）追加在后
  const order = [...declared]
  quickCmds.value.forEach((cmd) => {
    const g = (cmd.group ?? '').trim()
    if (g && !order.includes(g)) order.push(g)
  })
  for (const name of order) {
    grps.push({ name, items: [], empty: true })
  }
  quickCmds.value.forEach((cmd, idx) => {
    if (!matches(cmd)) return
    const g = (cmd.group ?? '').trim()
    if (!g) {
      ungrouped.push({ idx, cmd })
      return
    }
    const grp = grps.find((x) => x.name === g)
    if (grp) {
      grp.items.push({ idx, cmd })
      grp.empty = false
    }
  })
  const visibleGroups = q
    ? grps.filter((g) => g.items.length > 0 || g.name.toLowerCase().includes(q))
    : grps
  return { groups: visibleGroups, ungrouped }
})

const hasAnyFilteredItem = computed(
  () => grouped.value.ungrouped.length > 0 || grouped.value.groups.some((g) => g.items.length > 0)
)

function cmdPreviewLine(cmd: QuickCmd): string {
  return cmd.steps.map(stepPreview).join(' → ')
}

function cmdKindBadge(cmd: QuickCmd): { text: string; tone: 'hex' | 'multi' | 'plugin' } | null {
  if (cmd.steps.some((s) => s.type === 'plugin-action')) {
    return { text: 'EXT', tone: 'plugin' }
  }
  if (cmd.steps.length > 1) {
    return { text: t('quickCmdUi.stepsCount', { count: cmd.steps.length }), tone: 'multi' }
  }
  const first = cmd.steps[0]
  if (first?.type === 'cmd' && first.mode === 'hex') {
    return { text: 'HEX', tone: 'hex' }
  }
  return null
}

function isGroupExpanded(name: string): boolean {
  return Boolean(searchQuery.value.trim()) || !collapsed.value.has(name)
}

/** 全部可选分组（编辑弹窗自动补全）：命令上的分组 + 已声明的空分组 */
const groupNames = computed(() =>
  Array.from(
    new Set([
      ...groups.value.map((g) => g.trim()).filter(Boolean),
      ...quickCmds.value.map((c) => (c.group ?? '').trim()).filter(Boolean)
    ])
  )
)

function queryGroupSuggestions(query: string, cb: (items: { value: string }[]) => void): void {
  const q = query.trim().toLowerCase()
  const matched = groupNames.value
    .filter((g) => !q || g.toLowerCase().includes(q))
    .map((value) => ({ value }))
  cb(matched)
}

function toggleGroup(name: string): void {
  const next = new Set(collapsed.value)
  if (next.has(name)) next.delete(name)
  else next.add(name)
  collapsed.value = next
}

onMounted(() => {
  void loadOnce()
})

function openCmdDlg(idx = -1, steps?: QuickCmdStep[], prefillGroup?: string): void {
  cmdEditIdx.value = idx
  const src = idx >= 0 ? quickCmds.value[idx] : undefined
  cmdDraft.name = src?.name ?? ''
  cmdDraft.group = src?.group ?? prefillGroup ?? ''
  cmdDraft.icon = src?.icon ?? ''
  cmdDraft.steps = src
    ? JSON.parse(JSON.stringify(src.steps))
    : steps
      ? JSON.parse(JSON.stringify(steps))
      : []
  iconPopoverOpen.value = false
  cmdDlg.value = true
  void refreshPluginActions()
}

async function onSaveCmd(): Promise<void> {
  if (!cmdDraft.name.trim() || cmdDraft.steps.length === 0) {
    ElMessage.warning(t('quickCmd.required'))
    return
  }
  if (cmdDraft.steps.some(step => step.type === 'plugin-action' && (!step.instanceId || !step.actionId))) {
    ElMessage.warning(pluginConfigError.value || t('quickCmd.choosePlugin'))
    return
  }
  const iconVal = (cmdDraft.icon ?? '').trim()
  await saveCmd(
    {
      name: cmdDraft.name.trim(),
      group: cmdDraft.group?.trim() ?? '',
      ...(iconVal ? { icon: iconVal } : {}),
      steps: JSON.parse(JSON.stringify(cmdDraft.steps))
    },
    cmdEditIdx.value
  )
  cmdDlg.value = false
  ElMessage.success(t(cmdEditIdx.value >= 0 ? 'quickCmd.updated' : 'quickCmd.added'))
}

function addStep(type: QuickCmdStep['type']): void {
  if (type === 'cmd') cmdDraft.steps.push({ type: 'cmd', text: '', mode: 'ascii', crlf: true })
  else if (type === 'sleep') cmdDraft.steps.push({ type: 'sleep', ms: 500 })
  else if (type === 'plugin-action') {
    const first = pluginActions.value[0]
    cmdDraft.steps.push({ type, instanceId: first?.instanceId || '', actionId: first?.actionId || '' })
  }
  else cmdDraft.steps.push({ type: 'key', key: '\r' })
}

function delStep(idx: number): void {
  cmdDraft.steps.splice(idx, 1)
}

// ---------- 录制（停止后弹编辑窗整理保存） ----------
function onRecord(): void {
  const r = toggleRecord()
  if (!r.stopped) {
    ElMessage.success(t('quickCmd.recording'))
    return
  }
  if (r.steps.length === 0) {
    ElMessage.info(t('quickCmd.recordingEmpty'))
    return
  }
  openCmdDlg(-1, r.steps)
}

defineExpose({ finishRecording: () => { if (recording.value) onRecord() } })

// ---------- 回放 ----------
async function onPlay(cmd: QuickCmd): Promise<void> {
  if (!props.enabled) {
    ElMessage.warning(t('quickCmd.disconnected'))
    return
  }
  const usesPlugin = cmd.steps.some((step) => step?.type === 'plugin-action')
  const generation = usesPlugin ? props.getConnectionGeneration?.() : undefined
  const canContinue = (): boolean => props.enabled &&
    (generation === undefined || generation === props.getConnectionGeneration?.())
  if (usesPlugin && props.runPluginAction) await refreshPluginActions()
  const error = validatePlayback(cmd, props.runPluginAction ? pluginActions.value : undefined)
  if (error) {
    ElMessage.warning(usesPlugin && pluginConfigError.value ? pluginConfigError.value : error)
    return
  }
  if (!canContinue()) {
    ElMessage.warning(t('quickCmd.connectionChanged'))
    return
  }
  try { await playCmd(cmd, props.writer, canContinue, props.runPluginAction) } catch (failure) {
    ElMessage.warning(failure instanceof Error ? failure.message : t('quickCmd.runFailed'))
  }
}

// ---------- 多选 / 指针拖拽（排序 + 分组移动，兼容 Tauri WebView2/WKWebView） ----------
const selected = ref(new Set<string>())
/** 是否有命令正在拖动：只有拖动时才显示「移出分组」落区，平时侧栏底部就是干净的留白 */
const dragging = ref(false)
const dragOver = ref('') // 悬停目标：分组名 / '__tail__' / 'item:<name>'（插到该命令前） / 'itemafter:<name>'（插到该命令后）
const dragGrp = ref('') // 正在拖动的分组名
const grpDropOver = ref('') // 分组排序悬停目标
const cmdListRef = ref<HTMLElement | null>(null)
const dragGhost = reactive({ visible: false, label: '', x: 0, y: 0 })

const DRAG_THRESHOLD_PX = 5
let suppressClickUntil = 0

interface PointerDragState {
  kind: 'cmd' | 'group'
  name: string
  startX: number
  startY: number
  active: boolean
  preSelected: boolean
}
let activeDrag: PointerDragState | null = null

function isInteractiveControl(target: EventTarget | null): boolean {
  if (!(target instanceof Element)) return false
  return Boolean(target.closest('button, .el-button, input, textarea, select, a'))
}

function resetDragVisuals(): void {
  dragging.value = false
  dragOver.value = ''
  dragGrp.value = ''
  grpDropOver.value = ''
  dragGhost.visible = false
  dragGhost.label = ''
}

function detachPointerDragListeners(): void {
  const owner = ownerDocument.value
  owner.removeEventListener('pointermove', onDocPointerMove, true)
  owner.removeEventListener('pointerup', onDocPointerUp, true)
  owner.removeEventListener('pointercancel', onDocPointerCancel, true)
}

function cancelActivePointerDrag(): void {
  if (!activeDrag) return
  const wasActive = activeDrag.active
  const preSelected = activeDrag.preSelected
  const name = activeDrag.name
  const kind = activeDrag.kind
  activeDrag = null
  detachPointerDragListeners()
  if (wasActive && kind === 'cmd' && !preSelected) {
    const next = new Set(selected.value)
    next.delete(name)
    selected.value = next
  }
  resetDragVisuals()
}

function updateDropTargetFromPoint(clientX: number, clientY: number): void {
  const drag = activeDrag
  if (!drag || !drag.active) return

  // 列表边缘自动滚动
  const listEl = cmdListRef.value
  if (listEl) {
    const rect = listEl.getBoundingClientRect()
    if (clientY < rect.top + 24 && clientY > rect.top - 40) listEl.scrollTop -= 8
    else if (clientY > rect.bottom - 24 && clientY < rect.bottom + 40) listEl.scrollTop += 8
  }

  const el = ownerDocument.value.elementFromPoint(clientX, clientY)
  if (!el) {
    dragOver.value = ''
    grpDropOver.value = ''
    return
  }

  if (drag.kind === 'group') {
    const grpEl = el.closest('[data-group-head], [data-group-name]') as HTMLElement | null
    const targetGrp = grpEl?.dataset.groupHead ?? grpEl?.dataset.groupName ?? ''
    grpDropOver.value = targetGrp
    dragOver.value = ''
    return
  }

  // 拖动命令：优先命中底部移出分组落区 -> 命令行 -> 分组容器
  if (el.closest('[data-cmd-tail]')) {
    dragOver.value = '__tail__'
    grpDropOver.value = ''
    return
  }
  const itemEl = el.closest('[data-cmd-name]') as HTMLElement | null
  if (itemEl?.dataset.cmdName) {
    const targetName = itemEl.dataset.cmdName
    const rect = itemEl.getBoundingClientRect()
    dragOver.value = clientY - rect.top < rect.height / 2 ? `item:${targetName}` : `itemafter:${targetName}`
    grpDropOver.value = ''
    return
  }
  const grpEl = el.closest('[data-group-name]') as HTMLElement | null
  if (grpEl?.dataset.groupName) {
    dragOver.value = grpEl.dataset.groupName
    grpDropOver.value = ''
    return
  }
  dragOver.value = ''
  grpDropOver.value = ''
}

function onDocPointerMove(e: PointerEvent): void {
  const drag = activeDrag
  if (!drag) return
  if (!drag.active) {
    const dx = e.clientX - drag.startX
    const dy = e.clientY - drag.startY
    if (Math.hypot(dx, dy) < DRAG_THRESHOLD_PX) return
    drag.active = true
    if (drag.kind === 'cmd') {
      const next = new Set(selected.value)
      next.add(drag.name)
      selected.value = next
      dragging.value = true
      dragGhost.label = next.size > 1 ? `${drag.name} (+${next.size - 1})` : drag.name
    } else {
      dragGrp.value = drag.name
      dragGhost.label = drag.name
    }
    dragGhost.visible = true
  }
  e.preventDefault()
  dragGhost.x = e.clientX + 12
  dragGhost.y = e.clientY + 10
  updateDropTargetFromPoint(e.clientX, e.clientY)
}

function onDocPointerUp(e: PointerEvent): void {
  const drag = activeDrag
  if (!drag) return
  activeDrag = null
  detachPointerDragListeners()

  if (!drag.active) {
    resetDragVisuals()
    return
  }

  // 抑制拖拽释放后紧随其后的 click，避免误执行命令或折叠分组
  suppressClickUntil = Date.now() + 260
  updateDropTargetFromPoint(e.clientX, e.clientY)

  const targetDragOver = dragOver.value
  const targetGrpOver = grpDropOver.value
  const draggedGroup = dragGrp.value

  if (drag.kind === 'group') {
    resetDragVisuals()
    if (draggedGroup && targetGrpOver && draggedGroup !== targetGrpOver) {
      void reorderGroups(draggedGroup, targetGrpOver)
    }
    return
  }

  // 命令落点分发
  if (targetDragOver.startsWith('item:')) {
    void onItemDrop(targetDragOver.slice(5), false)
  } else if (targetDragOver.startsWith('itemafter:')) {
    void onItemDrop(targetDragOver.slice(10), true)
  } else if (targetDragOver === '__tail__') {
    void onDrop('')
  } else if (targetDragOver) {
    void onDrop(targetDragOver)
  } else if (!drag.preSelected) {
    const next = new Set(selected.value)
    next.delete(drag.name)
    selected.value = next
  }
  resetDragVisuals()
}

function onDocPointerCancel(): void {
  cancelActivePointerDrag()
}

function startPointerDrag(kind: 'cmd' | 'group', name: string, e: PointerEvent): void {
  if (e.button !== 0 || isInteractiveControl(e.target)) return
  cancelActivePointerDrag()
  activeDrag = {
    kind,
    name,
    startX: e.clientX,
    startY: e.clientY,
    active: false,
    preSelected: kind === 'cmd' && selected.value.has(name)
  }
  const owner = ownerDocument.value
  owner.addEventListener('pointermove', onDocPointerMove, true)
  owner.addEventListener('pointerup', onDocPointerUp, true)
  owner.addEventListener('pointercancel', onDocPointerCancel, true)
}

function onItemPointerDown(name: string, e: PointerEvent): void {
  startPointerDrag('cmd', name, e)
}

function onGrpPointerDown(name: string, e: PointerEvent): void {
  startPointerDrag('group', name, e)
}

/** 点击命令：Ctrl/Shift 多选，否则执行该命令 */
function onItemClick(name: string, e: MouseEvent): void {
  if (Date.now() < suppressClickUntil) return
  const cmd = quickCmds.value.find((c) => c.name === name)
  if (!cmd) return
  if (e.ctrlKey || e.metaKey || e.shiftKey) {
    const next = new Set(selected.value)
    if (next.has(name)) next.delete(name)
    else next.add(name)
    selected.value = next
    return
  }
  selected.value = new Set()
  onPlay(cmd)
}

function onGroupHeadClick(name: string): void {
  if (Date.now() < suppressClickUntil) return
  toggleGroup(name)
}

/** 命令行 drop：按悬停位置插到锚点前/后，组别跟随锚点（锚点在组内即移入该组） */
async function onItemDrop(anchorName: string, after: boolean): Promise<void> {
  const names = [...selected.value]
  if (names.length === 0) {
    dragOver.value = ''
    return
  }
  if (names.includes(anchorName) && names.length === 1) {
    selected.value = new Set()
    dragOver.value = ''
    return
  }
  const anchor = quickCmds.value.find((c) => c.name === anchorName)
  if (!anchor) {
    dragOver.value = ''
    return
  }
  const { beforeName, group } = resolveDropInsertion(quickCmds.value, anchorName, names, after)
  await reorderCmds(names, beforeName ?? '__end__', group)
  selected.value = new Set()
  dragOver.value = ''
}

/** 拖到分组（整组区域）：移入该组（保留在组尾部） */
async function onDrop(group: string): Promise<void> {
  if (selected.value.size === 0) return
  const names = [...selected.value]
  await moveToGroup(names, group)
  selected.value = new Set()
  dragOver.value = ''
}

onUnmounted(() => {
  cancelActivePointerDrag()
})

watchEffect((onCleanup) => {
  const owner = ownerDocument.value
  const cancelSelection = (e: KeyboardEvent) => {
    if (e.key === 'Escape') {
      if (activeDrag) cancelActivePointerDrag()
      else if (selected.value.size > 0) selected.value = new Set()
    }
  }
  owner.addEventListener('keydown', cancelSelection)
  onCleanup(() => owner.removeEventListener('keydown', cancelSelection))
})
// ---------- 导入 / 导出 ----------
async function onExport(): Promise<void> {
  const res = await exportCmds()
  if (res.ok) ElMessage.success(t('quickCmd.exported', { count: res.count }))
  else if (res.code !== 'CANCELLED' && res.error) ElMessage.warning(res.error)
}

async function onImport(): Promise<void> {
  const res = await importCmds()
  if (res.ok) {
    const srcName = res.source === 'mobaxterm' ? 'MobaXterm' : t('quickCmd.devkitConfig')
    ElMessage.success(t('quickCmd.imported', { source: srcName, count: res.count }))
  } else if (res.code !== 'CANCELLED' && res.error) {
    ElMessage.warning(res.error)
  }
}
</script>

<template>
  <div class="quick-cmd" :class="{ 'is-dragging': dragging || !!dragGrp }">
    <!-- 顶部标题栏 -->
    <div class="sessions-head cmd-head">
      <div class="cmd-head-title">
        <span class="cmd-title-text">{{ t('quickCmd.title') }}</span>
        <span v-if="quickCmds.length > 0" class="cmd-total-pill">{{ quickCmds.length }}</span>
      </div>
      <div class="cmd-head-actions">
        <el-tooltip v-if="quickCmds.length > 0" :content="t('quickCmdUi.toggleSearchTitle')" placement="top">
          <button
            type="button"
            class="head-icon-btn"
            :class="{ 'is-active': searchOpen }"
            :aria-label="t('quickCmdUi.toggleSearchTitle')"
            @click="toggleSearch"
          >
            <el-icon :size="13"><Search /></el-icon>
          </button>
        </el-tooltip>
        <el-tooltip
          :content="t(recording ? 'quickCmd.stopRecording' : 'quickCmd.startRecording')"
          placement="top"
        >
          <button
            type="button"
            class="head-icon-btn"
            :class="{ 'is-recording': recording }"
            :aria-label="t(recording ? 'quickCmd.stopRecording' : 'quickCmd.startRecording')"
            @click="onRecord"
          >
            <el-icon :size="14"><VideoCamera /></el-icon>
          </button>
        </el-tooltip>
        <el-tooltip :content="t('quickCmd.newAria')" placement="top">
          <button
            type="button"
            class="head-icon-btn"
            :aria-label="t('quickCmd.newAria')"
            @click="openCmdDlg(-1)"
          >
            <el-icon :size="14"><Plus /></el-icon>
          </button>
        </el-tooltip>
        <el-dropdown trigger="click" placement="bottom-end">
          <button type="button" class="head-icon-btn" :aria-label="t('quickCmd.menuAria')">
            <el-icon :size="14"><MoreFilled /></el-icon>
          </button>
          <template #dropdown>
            <el-dropdown-menu>
              <el-dropdown-item :icon="FolderAdd" @click="newGroupDlg = true">
                {{ t('quickCmd.newGroup') }}
              </el-dropdown-item>
              <el-dropdown-item :icon="Upload" divided @click="onImport">
                {{ t('quickCmd.import') }}
              </el-dropdown-item>
              <el-dropdown-item :icon="Download" @click="onExport">
                {{ t('quickCmd.export') }}
              </el-dropdown-item>
            </el-dropdown-menu>
          </template>
        </el-dropdown>
      </div>
    </div>

    <!-- 快捷筛选栏（按需点击 🔍 展开，平时不占高度） -->
    <div v-if="searchOpen && quickCmds.length > 0" class="cmd-search">
      <el-icon class="cmd-search-icon" :size="12"><Search /></el-icon>
      <input
        ref="searchInputRef"
        v-model="searchQuery"
        type="text"
        class="cmd-search-input"
        :placeholder="t('quickCmdUi.searchPlaceholder')"
        @keydown.esc.stop="toggleSearch"
      />
      <button
        type="button"
        class="cmd-search-clear"
        @click="searchQuery ? (searchQuery = '') : toggleSearch()"
      >
        <el-icon :size="11"><Close /></el-icon>
      </button>
    </div>

    <!-- 状态提示条（录制中 / 回放中 / 多选） -->
    <div v-if="recording" class="cmd-status-pill is-recording" @click="onRecord">
      <i class="pulse-dot" aria-hidden="true" />
      <span>{{ t('quickCmdUi.recordingHint', { count: recordedCount }) }}</span>
    </div>
    <div v-else-if="playing" class="cmd-status-pill is-playing">
      <i class="pulse-dot" aria-hidden="true" />
      <span>{{ t('quickCmdUi.playingHint') }}</span>
    </div>
    <div v-if="selected.size > 0" class="cmd-status-pill is-selected">
      <span>{{ t('quickCmdUi.selectedHint', { count: selected.size }) }}</span>
      <button type="button" class="pill-close" @click="selected = new Set()">
        <el-icon :size="11"><Close /></el-icon>
      </button>
    </div>

    <div ref="cmdListRef" class="cmd-list">
      <!-- 分组（可展开/收起；整组作为拖放目标，命令拖到组内任意处即可移入） -->
      <div
        v-for="g in grouped.groups"
        :key="g.name"
        class="cmd-group"
        :class="{ 'drop-hover': dragOver === g.name }"
        :data-group-name="g.name"
      >
        <div
          class="cmd-group-head"
          :class="{ 'grp-drop-hover': grpDropOver === g.name, 'is-open': isGroupExpanded(g.name) }"
          :data-group-head="g.name"
          :title="t('quickCmdUi.dragGroupTitle')"
          @click="onGroupHeadClick(g.name)"
          @pointerdown="onGrpPointerDown(g.name, $event)"
        >
          <el-icon class="grp-arrow" :class="{ 'is-open': isGroupExpanded(g.name) }">
            <ArrowRight />
          </el-icon>
          <span class="grp-name">{{ g.name }}</span>
          <span class="grp-count">{{ g.items.length }}</span>
          <span class="grp-actions">
            <button
              type="button"
              class="mini-icon-btn"
              :title="t('quickCmdUi.addToGroupIconTitle')"
              @click.stop="openCmdDlg(-1, undefined, g.name)"
            >
              <el-icon :size="12"><Plus /></el-icon>
            </button>
            <button
              type="button"
              class="mini-icon-btn"
              :title="t('quickCmdUi.renameGroupTitle')"
              @click.stop="openRenameDlg(g.name)"
            >
              <el-icon :size="12"><EditPen /></el-icon>
            </button>
            <button
              v-if="g.empty"
              type="button"
              class="mini-icon-btn is-danger"
              :title="t('quickCmdUi.deleteEmptyGroupTitle')"
              @click.stop="removeGroup(g.name)"
            >
              <el-icon :size="12"><Delete /></el-icon>
            </button>
          </span>
        </div>
        <div v-if="isGroupExpanded(g.name)" class="cmd-group-body">
          <div
            v-for="it in g.items"
            :key="it.cmd.name"
            class="cmd-item"
            :class="[
              selected.has(it.cmd.name) ? 'selected' : '',
              dragOver === 'item:' + it.cmd.name ? 'drop-before' : '',
              dragOver === 'itemafter:' + it.cmd.name ? 'drop-after' : '',
              !props.enabled ? 'is-muted' : ''
            ]"
            :data-cmd-name="it.cmd.name"
            :data-drag="dragging && selected.has(it.cmd.name) ? '1' : undefined"
            :title="t('quickCmdUi.runCmdTitle', { preview: cmdPreviewLine(it.cmd) })"
            @click="onItemClick(it.cmd.name, $event)"
            @pointerdown="onItemPointerDown(it.cmd.name, $event)"
          >
            <span class="cmd-ico" aria-hidden="true">
              <img
                v-if="resolveQuickCmdIcon(it.cmd).kind === 'image'"
                :src="(resolveQuickCmdIcon(it.cmd) as { kind: 'image'; src: string }).src"
                class="cmd-ico-img"
                alt=""
              />
              <el-icon
                v-else
                :size="13"
                :style="{ color: (resolveQuickCmdIcon(it.cmd) as { kind: 'preset'; preset: { color: string } }).preset.color }"
              >
                <component :is="(resolveQuickCmdIcon(it.cmd) as { kind: 'preset'; preset: { component: object } }).preset.component" />
              </el-icon>
            </span>
            <span class="cmd-name">{{ it.cmd.name }}</span>
            <span
              v-if="cmdKindBadge(it.cmd)"
              class="cmd-badge"
              :class="`is-${cmdKindBadge(it.cmd)?.tone}`"
            >
              {{ cmdKindBadge(it.cmd)?.text }}
            </span>
            <span class="cmd-ops">
              <button type="button" class="mini-icon-btn" @click.stop="copyCmd(it.cmd.name)">
                <el-icon :size="12"><CopyDocument /></el-icon>
              </button>
              <button type="button" class="mini-icon-btn" @click.stop="openCmdDlg(it.idx)">
                <el-icon :size="12"><EditPen /></el-icon>
              </button>
              <button type="button" class="mini-icon-btn is-danger" @click.stop="removeCmd(it.cmd.name)">
                <el-icon :size="12"><Delete /></el-icon>
              </button>
            </span>
          </div>
          <button
            v-if="g.empty && !searchQuery.trim()"
            type="button"
            class="cmd-empty-inline"
            @click="openCmdDlg(-1, undefined, g.name)"
          >
            {{ t('quickCmdUi.addToGroup') }}
          </button>
        </div>
      </div>

      <!-- 未分组（拖放目标：把命令拖来这里移出分组） -->
      <div
        v-for="it in grouped.ungrouped"
        :key="it.cmd.name"
        class="cmd-item"
        :class="[
          selected.has(it.cmd.name) ? 'selected' : '',
          dragOver === 'item:' + it.cmd.name ? 'drop-before' : '',
          dragOver === 'itemafter:' + it.cmd.name ? 'drop-after' : '',
          !props.enabled ? 'is-muted' : ''
        ]"
        :data-cmd-name="it.cmd.name"
        :data-drag="dragging && selected.has(it.cmd.name) ? '1' : undefined"
        :title="t('quickCmdUi.runCmdTitle', { preview: cmdPreviewLine(it.cmd) })"
        @click="onItemClick(it.cmd.name, $event)"
        @pointerdown="onItemPointerDown(it.cmd.name, $event)"
      >
        <span class="cmd-ico" aria-hidden="true">
          <img
            v-if="resolveQuickCmdIcon(it.cmd).kind === 'image'"
            :src="(resolveQuickCmdIcon(it.cmd) as { kind: 'image'; src: string }).src"
            class="cmd-ico-img"
            alt=""
          />
          <el-icon
            v-else
            :size="13"
            :style="{ color: (resolveQuickCmdIcon(it.cmd) as { kind: 'preset'; preset: { color: string } }).preset.color }"
          >
            <component :is="(resolveQuickCmdIcon(it.cmd) as { kind: 'preset'; preset: { component: object } }).preset.component" />
          </el-icon>
        </span>
        <span class="cmd-name">{{ it.cmd.name }}</span>
        <span
          v-if="cmdKindBadge(it.cmd)"
          class="cmd-badge"
          :class="`is-${cmdKindBadge(it.cmd)?.tone}`"
        >
          {{ cmdKindBadge(it.cmd)?.text }}
        </span>
        <span class="cmd-ops">
          <button type="button" class="mini-icon-btn" @click.stop="copyCmd(it.cmd.name)">
            <el-icon :size="12"><CopyDocument /></el-icon>
          </button>
          <button type="button" class="mini-icon-btn" @click.stop="openCmdDlg(it.idx)">
            <el-icon :size="12"><EditPen /></el-icon>
          </button>
          <button type="button" class="mini-icon-btn is-danger" @click.stop="removeCmd(it.cmd.name)">
            <el-icon :size="12"><Delete /></el-icon>
          </button>
        </span>
      </div>

      <!-- 空状态卡片 -->
      <div v-if="quickCmds.length === 0 && grouped.groups.length === 0" class="cmd-empty-card">
        <div class="cmd-empty-icon">
          <el-icon :size="20"><VideoPlay /></el-icon>
        </div>
        <p class="cmd-empty-desc">{{ emptyHint ?? t('quickCmdUi.defaultEmptyHint') }}</p>
        <div class="cmd-empty-actions">
          <button type="button" class="cmd-cta primary" @click="openCmdDlg(-1)">
            <el-icon :size="12"><Plus /></el-icon>
            <span>{{ t('quickCmdUi.addCmdCta') }}</span>
          </button>
          <button type="button" class="cmd-cta" @click="onRecord">
            <el-icon :size="12"><VideoCamera /></el-icon>
            <span>{{ t('quickCmdUi.recordCta') }}</span>
          </button>
        </div>
      </div>

      <!-- 搜索无结果 -->
      <div v-else-if="searchQuery.trim() && !hasAnyFilteredItem" class="cmd-no-match">
        {{ t('quickCmdUi.noMatch') }}
      </div>
    </div>

    <!-- 列表下方的空白：平时就是留白，拖命令时才变成「移出分组」落区。
         放在滚动区之外，命令再多也不会被挤走，侧栏剩余高度也有了用途 -->
    <div
      class="cmd-tail"
      :class="{ active: dragOver === '__tail__', visible: dragging }"
      data-cmd-tail="1"
    >
      <span v-if="dragging">{{ t('quickCmdUi.dropOutGroup') }}</span>
    </div>

    <div
      v-if="dragGhost.visible"
      class="drag-ghost"
      :style="{ left: dragGhost.x + 'px', top: dragGhost.y + 'px' }"
    >
      {{ dragGhost.label }}
    </div>

    <!-- 新建分组 -->
    <el-dialog v-model="newGroupDlg" :title="t('quickCmdUi.newGroupTitle')" width="320px" append-to-body>
      <el-input
        v-model="newGroupName"
        :placeholder="t('quickCmdUi.newGroupPlaceholder')"
        @keydown.enter="onNewGroup"
      />
      <template #footer>
        <el-button @click="newGroupDlg = false">{{ t('quickCmdUi.cancel') }}</el-button>
        <el-button type="primary" @click="onNewGroup">{{ t('quickCmdUi.createGroup') }}</el-button>
      </template>
    </el-dialog>

    <!-- 重命名分组 -->
    <el-dialog v-model="renameDlg" :title="t('quickCmdUi.renameGroupTitle')" width="320px" append-to-body>
      <el-input
        v-model="renameCache"
        :placeholder="t('quickCmdUi.renameGroupPlaceholder')"
        @keydown.enter="onRename"
      />
      <template #footer>
        <el-button @click="renameDlg = false">{{ t('quickCmdUi.cancel') }}</el-button>
        <el-button type="primary" @click="onRename">{{ t('quickCmdUi.save') }}</el-button>
      </template>
    </el-dialog>

    <!-- 步骤编辑弹窗 -->
    <el-dialog
      v-model="cmdDlg"
      :title="cmdEditIdx >= 0 ? t('quickCmdUi.editCmdTitle') : t('quickCmdUi.addCmdTitle')"
      width="560px"
      append-to-body
    >
      <el-form label-width="70px" size="small" @submit.prevent>
        <el-form-item :label="t('quickCmdUi.fieldName')">
          <div class="name-with-icon">
            <el-popover
              v-model:visible="iconPopoverOpen"
              trigger="click"
              placement="bottom-start"
              :width="312"
            >
              <template #reference>
                <button
                  type="button"
                  class="icon-pick-btn"
                  :title="t('quickCmdUi.chooseIconTitle')"
                >
                  <img
                    v-if="draftResolvedIcon.kind === 'image'"
                    :src="draftResolvedIcon.src"
                    class="cmd-ico-img"
                    alt=""
                  />
                  <el-icon v-else :size="15" :style="{ color: draftResolvedIcon.preset.color }">
                    <component :is="draftResolvedIcon.preset.component" />
                  </el-icon>
                </button>
              </template>
              <div class="icon-picker">
                <div class="icon-grid">
                  <button
                    v-for="p in QUICK_CMD_ICON_PRESETS"
                    :key="p.id"
                    type="button"
                    class="icon-cell"
                    :class="{ active: cmdDraft.icon === `preset:${p.id}` }"
                    :title="p.label"
                    @click="selectPresetIcon(p.id)"
                  >
                    <el-icon :size="15" :style="{ color: p.color }">
                      <component :is="p.component" />
                    </el-icon>
                  </button>
                </div>
                <div class="icon-picker-foot">
                  <input
                    ref="iconFileInputRef"
                    type="file"
                    accept="image/png,image/svg+xml,image/webp,image/x-icon,image/jpeg,image/gif"
                    style="display: none"
                    @change="onIconFileSelected"
                  />
                  <el-button size="small" :icon="Upload" @click="triggerIconUpload">
                    {{ t('quickCmdUi.importIcon') }}
                  </el-button>
                  <el-button size="small" text @click="resetDraftIcon">
                    {{ t('quickCmdUi.resetDefaultIcon') }}
                  </el-button>
                </div>
              </div>
            </el-popover>
            <el-input
              v-model="cmdDraft.name"
              :placeholder="t('quickCmdUi.cmdNamePlaceholder')"
              style="flex: 1"
            />
          </div>
        </el-form-item>
        <el-form-item :label="t('quickCmdUi.fieldGroup')">
          <el-autocomplete
            v-model="cmdDraft.group"
            :fetch-suggestions="queryGroupSuggestions"
            :trigger-on-focus="true"
            clearable
            :placeholder="t('quickCmdUi.groupSelectPlaceholder')"
            style="width: 100%"
          />
        </el-form-item>
      </el-form>
      <div class="steps-head">
        <span>{{ t('quickCmdUi.stepsLabel') }}</span>
        <span>
          <el-button size="small" text :icon="Plus" @click="addStep('cmd')">{{ t('quickCmdUi.stepCmd') }}</el-button>
          <el-button size="small" text :icon="Timer" @click="addStep('sleep')">{{ t('quickCmdUi.stepSleep') }}</el-button>
          <el-button size="small" text :icon="EditPen" @click="addStep('key')">{{ t('quickCmdUi.stepKey') }}</el-button>
          <el-button v-if="runPluginAction" size="small" text :icon="Plus" @click="addStep('plugin-action')">{{ t('quickCmdUi.stepPluginAction') }}</el-button>
        </span>
      </div>
      <div class="steps-list">
        <div v-for="(st, i) in cmdDraft.steps" :key="i" class="step-row">
          <span class="step-idx">{{ i + 1 }}</span>
          <template v-if="st.type === 'cmd'">
            <el-select v-model="st.mode" size="small" style="width: 78px">
              <el-option value="ascii" label="ASCII" />
              <el-option value="hex" label="HEX" />
            </el-select>
            <el-input
              v-model="st.text"
              size="small"
              class="step-input"
              :placeholder="st.mode === 'hex' ? 'AA 55 01' : t('quickCmdUi.cmdTextPlaceholder')"
            />
            <el-checkbox v-model="st.crlf" size="small">{{ t('quickCmdUi.newline') }}</el-checkbox>
          </template>
          <template v-else-if="st.type === 'sleep'">
            <el-tag size="small" type="info" effect="plain">{{ t('quickCmdUi.stepSleep') }}</el-tag>
            <el-input-number
              v-model="st.ms"
              :min="100"
              :step="100"
              size="small"
              controls-position="right"
              style="width: 110px"
            />
            <span class="hint">ms</span>
          </template>
          <template v-else-if="st.type === 'plugin-action'">
            <el-tag size="small" effect="plain">{{ t('quickCmdUi.stepPluginAction') }}</el-tag>
            <el-select :model-value="selectedPluginAction(st)" size="small" class="step-input" :placeholder="t('quickCmdUi.pickPluginAction')" @change="(value: string) => selectPluginAction(st, value)">
              <el-option v-if="selectedPluginAction(st) && !pluginActionAvailable(st)" :value="selectedPluginAction(st)" :label="(st.instanceId || '') + ' / ' + (st.actionId || '') + t('quickCmdUi.unavailableSuffix')" disabled />
              <el-option v-for="action in pluginActions" :key="pluginActionKey(action.instanceId, action.actionId)" :value="pluginActionKey(action.instanceId, action.actionId)" :label="action.instanceLabel + ' · ' + action.label" />
            </el-select>
            <el-button link type="primary" size="small" @click="emit('request-plugin-config')">{{ t('quickCmdUi.managePlugins') }}</el-button>
          </template>
          <template v-else-if="st.type === 'key'">
            <el-tag size="small" type="warning" effect="plain">{{ t('quickCmdUi.stepKey') }}</el-tag>
            <el-select v-model="st.key" size="small" filterable class="step-input">
              <el-option v-for="k in TERM_KEYS" :key="k.name" :value="k.seq" :label="k.name" />
            </el-select>
            <span class="hint">{{ keyName(st.key ?? '') }}</span>
          </template>
          <span v-else class="hint">{{ t('quickCmdUi.unsupportedStep') }}</span>
          <el-button link type="danger" size="small" @click="delStep(i)">
            <el-icon><Delete /></el-icon>
          </el-button>
        </div>
        <div v-if="pluginConfigError && cmdDraft.steps.some(step => step.type === 'plugin-action')" class="hint">{{ pluginConfigError }}</div>
        <div v-if="cmdDraft.steps.length === 0" class="hint" style="padding: 8px">
          {{ t('quickCmdUi.noStepsHint') }}
        </div>
      </div>
      <template #footer>
        <el-button @click="cmdDlg = false">{{ t('quickCmdUi.cancel') }}</el-button>
        <el-button type="primary" @click="onSaveCmd">{{ t('quickCmdUi.save') }}</el-button>
      </template>
    </el-dialog>
  </div>
</template>

<style scoped>
/* 组件填满侧栏：标题固定，列表自己滚动，剩下的高度留给底部落区 */
.quick-cmd {
  display: flex;
  flex-direction: column;
  flex: 1 1 auto;
  min-height: 0;
  gap: 8px;
}

.quick-cmd.is-dragging {
  user-select: none;
  cursor: grabbing;
}

.drag-ghost {
  position: fixed;
  z-index: 9999;
  pointer-events: none;
  padding: 5px 11px;
  border-radius: 7px;
  font-size: 12px;
  font-weight: 500;
  color: var(--el-color-primary);
  background: color-mix(in srgb, var(--el-bg-color-overlay) 92%, var(--el-color-primary) 8%);
  border: 1px solid color-mix(in srgb, var(--el-color-primary) 65%, transparent);
  box-shadow: 0 8px 24px rgba(0, 0, 0, 0.28);
  white-space: nowrap;
  max-width: 220px;
  overflow: hidden;
  text-overflow: ellipsis;
}

/* ---------- 顶栏 ---------- */
.cmd-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 6px;
  padding: 2px 2px 6px;
  border-bottom: 1px solid color-mix(in srgb, var(--el-border-color-lighter) 80%, transparent);
  flex: none;
}

.cmd-head-title {
  display: flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
}

.cmd-title-text {
  font-size: 12px;
  font-weight: 600;
  letter-spacing: 0.03em;
  color: var(--el-text-color-primary);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

.cmd-total-pill {
  font-size: 10.5px;
  font-family: var(--font-mono);
  font-weight: 600;
  line-height: 1;
  padding: 3px 6px;
  border-radius: 999px;
  color: var(--el-text-color-secondary);
  background: color-mix(in srgb, var(--el-fill-color) 85%, transparent);
  border: 1px solid color-mix(in srgb, var(--el-border-color-lighter) 85%, transparent);
}

.cmd-head-actions {
  display: flex;
  align-items: center;
  gap: 2px;
  flex: none;
}

.head-icon-btn {
  width: 24px;
  height: 24px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  padding: 0;
  border: 1px solid transparent;
  border-radius: 6px;
  background: transparent;
  color: var(--el-text-color-secondary);
  cursor: pointer;
  transition: background 0.14s ease, color 0.14s ease, border-color 0.14s ease;
}

.head-icon-btn:hover {
  background: var(--el-fill-color);
  color: var(--el-text-color-primary);
  border-color: color-mix(in srgb, var(--el-border-color) 65%, transparent);
}

.head-icon-btn.is-active {
  color: var(--el-color-primary);
  background: color-mix(in srgb, var(--el-color-primary) 14%, transparent);
  border-color: color-mix(in srgb, var(--el-color-primary) 38%, transparent);
}

.head-icon-btn.is-recording {
  color: var(--el-color-danger);
  background: color-mix(in srgb, var(--el-color-danger) 14%, transparent);
  border-color: color-mix(in srgb, var(--el-color-danger) 40%, transparent);
}

/* ---------- 筛选输入框 ---------- */
.cmd-search {
  position: relative;
  display: flex;
  align-items: center;
  flex: none;
  height: 28px;
  padding: 0 8px;
  gap: 6px;
  border-radius: 7px;
  background: color-mix(in srgb, var(--el-fill-color-darker) 82%, transparent);
  border: 1px solid color-mix(in srgb, var(--el-border-color-lighter) 90%, transparent);
  transition: border-color 0.15s ease, background 0.15s ease;
}

.cmd-search:focus-within {
  border-color: color-mix(in srgb, var(--el-color-primary) 65%, transparent);
  background: var(--el-bg-color-page);
}

.cmd-search-icon {
  flex: none;
  color: var(--el-text-color-placeholder);
}

.cmd-search-input {
  flex: 1;
  min-width: 0;
  border: 0;
  outline: 0;
  background: transparent;
  color: var(--el-text-color-primary);
  font-size: 12px;
  line-height: 1;
}

.cmd-search-input::placeholder {
  color: var(--el-text-color-placeholder);
}

.cmd-search-clear {
  flex: none;
  width: 16px;
  height: 16px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  padding: 0;
  border: 0;
  border-radius: 4px;
  background: transparent;
  color: var(--el-text-color-secondary);
  cursor: pointer;
}

.cmd-search-clear:hover {
  background: var(--el-fill-color);
  color: var(--el-text-color-primary);
}

/* ---------- 状态胶囊 ---------- */
.cmd-status-pill {
  flex: none;
  display: flex;
  align-items: center;
  gap: 6px;
  padding: 5px 8px;
  border-radius: 7px;
  font-size: 11.5px;
  line-height: 1.35;
}

.cmd-status-pill.is-recording {
  cursor: pointer;
  color: var(--el-color-danger);
  background: color-mix(in srgb, var(--el-color-danger) 12%, transparent);
  border: 1px solid color-mix(in srgb, var(--el-color-danger) 32%, transparent);
}

.cmd-status-pill.is-playing {
  color: var(--el-color-primary);
  background: color-mix(in srgb, var(--el-color-primary) 12%, transparent);
  border: 1px solid color-mix(in srgb, var(--el-color-primary) 32%, transparent);
}

.cmd-status-pill.is-selected {
  justify-content: space-between;
  color: var(--el-color-primary);
  background: color-mix(in srgb, var(--el-color-primary) 10%, transparent);
  border: 1px solid color-mix(in srgb, var(--el-color-primary) 28%, transparent);
}

.pill-close {
  flex: none;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 16px;
  height: 16px;
  padding: 0;
  border: 0;
  border-radius: 4px;
  background: transparent;
  color: inherit;
  cursor: pointer;
}

.pill-close:hover {
  background: color-mix(in srgb, currentColor 14%, transparent);
}

.pulse-dot {
  flex: none;
  width: 6px;
  height: 6px;
  border-radius: 50%;
  background: currentColor;
  animation: cmd-pulse 1.2s ease-in-out infinite;
}

@keyframes cmd-pulse {
  0%,
  100% {
    opacity: 1;
    transform: scale(1);
  }
  50% {
    opacity: 0.35;
    transform: scale(0.75);
  }
}

.hint {
  font-size: 12px;
  color: var(--el-text-color-secondary);
}

/* ---------- 命令列表 ---------- */
.cmd-list {
  display: flex;
  flex-direction: column;
  gap: 2px;
  flex: 1 1 auto;
  min-height: 0;
  overflow-y: auto;
  padding-right: 2px;
}

/* 列表下方的落区：平时高度为 0；拖命令时展开成虚线框接收「移出分组」 */
.cmd-tail {
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  justify-content: center;
  height: 0;
  border-radius: 7px;
  font-size: 11.5px;
  color: var(--el-text-color-secondary);
  transition: height 0.14s ease, background 0.14s ease, border-color 0.14s ease;
}

.cmd-tail.visible {
  height: 40px;
  border: 1px dashed var(--el-border-color);
  background: color-mix(in srgb, var(--el-fill-color-darker) 50%, transparent);
}

.cmd-tail.active {
  border: 1px dashed var(--el-color-primary);
  color: var(--el-color-primary);
  background: color-mix(in srgb, var(--el-color-primary) 10%, transparent);
}

/* ---------- 分组 ---------- */
.cmd-group {
  display: flex;
  flex-direction: column;
  gap: 2px;
  margin-bottom: 4px;
  border-radius: 8px;
  transition: background 0.14s ease;
}

.cmd-group.drop-hover {
  background: color-mix(in srgb, var(--el-color-primary) 10%, transparent);
  outline: 1px dashed color-mix(in srgb, var(--el-color-primary) 70%, transparent);
}

.cmd-group-head {
  display: flex;
  align-items: center;
  gap: 4px;
  height: 22px;
  padding: 0 5px;
  border-radius: 5px;
  font-size: 11.5px;
  font-weight: 600;
  color: var(--el-text-color-secondary);
  cursor: pointer;
  user-select: none;
  transition: background 0.14s ease, color 0.14s ease;
}

.cmd-group-head:hover {
  background: color-mix(in srgb, var(--el-fill-color) 75%, transparent);
  color: var(--el-text-color-primary);
}

.cmd-group-head.is-open {
  color: var(--el-text-color-primary);
}

.grp-drop-hover {
  outline: 1px dashed var(--el-color-primary);
  background: color-mix(in srgb, var(--el-color-primary) 12%, transparent);
}

.grp-arrow {
  flex: none;
  font-size: 11px;
  color: var(--el-text-color-placeholder);
  transition: transform 0.16s ease, color 0.14s ease;
}

.grp-arrow.is-open {
  transform: rotate(90deg);
  color: var(--el-color-primary);
}

.grp-name {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.grp-count {
  flex: none;
  font-size: 10px;
  font-family: var(--font-mono);
  color: var(--el-text-color-placeholder);
  padding: 1px 5px;
  border-radius: 999px;
  background: color-mix(in srgb, var(--el-fill-color) 70%, transparent);
}

.grp-actions {
  display: none;
  align-items: center;
  gap: 1px;
  flex: none;
}

.cmd-group-head:hover .grp-count {
  display: none;
}

.cmd-group-head:hover .grp-actions {
  display: inline-flex;
}

.cmd-group-body {
  display: flex;
  flex-direction: column;
  gap: 2px;
  margin-left: 8px;
  padding-left: 6px;
  border-left: 1px solid color-mix(in srgb, var(--el-border-color-lighter) 85%, transparent);
}

/* ---------- 单行高密度命令项（方案 A · 27px） ---------- */
.cmd-item {
  position: relative;
  display: flex;
  align-items: center;
  gap: 6px;
  height: 27px;
  padding: 0 7px;
  border-radius: 6px;
  border: 1px solid transparent;
  background: transparent;
  cursor: pointer;
  overflow: hidden;
  flex: none;
  transition:
    background 0.13s ease,
    border-color 0.13s ease,
    box-shadow 0.13s ease,
    transform 0.08s ease;
}

.cmd-item:hover {
  background: color-mix(in srgb, var(--el-fill-color) 82%, transparent);
  border-color: color-mix(in srgb, var(--el-color-primary) 42%, var(--el-border-color));
  box-shadow: inset 2px 0 0 var(--el-color-primary);
}

.cmd-item:active {
  transform: scale(0.992);
}

.cmd-item.is-muted .cmd-ico {
  opacity: 0.55;
}

.cmd-item.selected {
  background: color-mix(in srgb, var(--el-color-primary) 12%, transparent) !important;
  border-color: color-mix(in srgb, var(--el-color-primary) 70%, transparent);
}

.cmd-item[data-drag] {
  opacity: 0.45;
}

.cmd-item.drop-before {
  box-shadow: inset 0 2px 0 var(--el-color-primary);
  background: color-mix(in srgb, var(--el-color-primary) 10%, transparent);
}

.cmd-item.drop-after {
  box-shadow: inset 0 -2px 0 var(--el-color-primary);
  background: color-mix(in srgb, var(--el-color-primary) 10%, transparent);
}

.cmd-ico {
  flex: none;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 15px;
  height: 15px;
  border-radius: 3px;
  overflow: hidden;
}

.cmd-ico-img {
  width: 14px;
  height: 14px;
  object-fit: contain;
  display: block;
}

.cmd-name {
  flex: 1;
  min-width: 0;
  font-size: 12.5px;
  font-weight: 500;
  line-height: 1;
  color: var(--el-text-color-primary);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

.cmd-badge {
  flex: none;
  font-size: 9.5px;
  font-family: var(--font-mono);
  font-weight: 600;
  line-height: 1;
  padding: 2px 4px;
  border-radius: 4px;
  letter-spacing: 0.02em;
  transition: opacity 0.12s ease;
}

.cmd-item:hover .cmd-badge {
  opacity: 0;
}

.cmd-badge.is-multi {
  color: var(--el-color-primary);
  background: color-mix(in srgb, var(--el-color-primary) 14%, transparent);
}

.cmd-badge.is-hex {
  color: #f59e0b;
  background: rgba(245, 158, 11, 0.14);
}

.cmd-badge.is-plugin {
  color: #a78bfa;
  background: rgba(167, 139, 250, 0.15);
}

/* 悬浮操作胶囊：平滑渐入且不挤动标题布局 */
.cmd-ops {
  position: absolute;
  top: 50%;
  right: 3px;
  transform: translateY(-50%);
  display: inline-flex;
  align-items: center;
  gap: 1px;
  padding: 1px 3px;
  border-radius: 5px;
  background: color-mix(in srgb, var(--el-bg-color-overlay) 94%, var(--el-fill-color) 6%);
  border: 1px solid color-mix(in srgb, var(--el-border-color) 70%, transparent);
  box-shadow: 0 2px 8px rgba(0, 0, 0, 0.22);
  opacity: 0;
  pointer-events: none;
  transition: opacity 0.12s ease;
}

.cmd-item:hover .cmd-ops {
  opacity: 1;
  pointer-events: auto;
}

.mini-icon-btn {
  width: 19px;
  height: 19px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  padding: 0;
  border: 0;
  border-radius: 4px;
  background: transparent;
  color: var(--el-text-color-secondary);
  cursor: pointer;
  transition: background 0.12s ease, color 0.12s ease;
}

.mini-icon-btn:hover {
  background: var(--el-fill-color);
  color: var(--el-text-color-primary);
}

.mini-icon-btn.is-danger:hover {
  background: color-mix(in srgb, var(--el-color-danger) 14%, transparent);
  color: var(--el-color-danger);
}

/* ---------- 空分组 / 空状态 / 无匹配 ---------- */
.cmd-empty-inline {
  width: 100%;
  text-align: left;
  padding: 6px 8px;
  border-radius: 6px;
  border: 1px dashed color-mix(in srgb, var(--el-border-color) 75%, transparent);
  background: transparent;
  font-size: 11.5px;
  color: var(--el-text-color-secondary);
  cursor: pointer;
  transition: border-color 0.14s ease, color 0.14s ease, background 0.14s ease;
}

.cmd-empty-inline:hover {
  border-color: var(--el-color-primary);
  color: var(--el-color-primary);
  background: color-mix(in srgb, var(--el-color-primary) 8%, transparent);
}

.cmd-empty-card {
  display: flex;
  flex-direction: column;
  align-items: center;
  text-align: center;
  gap: 8px;
  margin-top: 8px;
  padding: 18px 12px;
  border-radius: 10px;
  border: 1px dashed color-mix(in srgb, var(--el-border-color) 80%, transparent);
  background: color-mix(in srgb, var(--el-fill-color-darker) 45%, transparent);
}

.cmd-empty-icon {
  width: 36px;
  height: 36px;
  border-radius: 10px;
  display: flex;
  align-items: center;
  justify-content: center;
  color: var(--el-color-primary);
  background: color-mix(in srgb, var(--el-color-primary) 12%, transparent);
  border: 1px solid color-mix(in srgb, var(--el-color-primary) 26%, transparent);
}

.cmd-empty-desc {
  margin: 0;
  font-size: 11.5px;
  line-height: 1.5;
  color: var(--el-text-color-secondary);
}

.cmd-empty-actions {
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 6px;
  flex-wrap: wrap;
  margin-top: 2px;
}

.cmd-cta {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  padding: 5px 10px;
  border-radius: 6px;
  font-size: 11.5px;
  font-weight: 500;
  border: 1px solid var(--el-border-color);
  background: var(--el-bg-color-overlay);
  color: var(--el-text-color-primary);
  cursor: pointer;
  transition: border-color 0.14s ease, background 0.14s ease, color 0.14s ease;
}

.cmd-cta:hover {
  border-color: var(--el-color-primary);
  color: var(--el-color-primary);
}

.cmd-cta.primary {
  background: var(--el-color-primary);
  border-color: var(--el-color-primary);
  color: #fff;
}

.cmd-cta.primary:hover {
  background: var(--el-color-primary-light-3);
  border-color: var(--el-color-primary-light-3);
  color: #fff;
}

.cmd-no-match {
  padding: 18px 8px;
  text-align: center;
  font-size: 12px;
  color: var(--el-text-color-placeholder);
}

/* ---------- 图标选择器 ---------- */
.name-with-icon {
  display: flex;
  align-items: center;
  gap: 8px;
  width: 100%;
}

.icon-pick-btn {
  flex: none;
  width: 28px;
  height: 24px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  padding: 0;
  border-radius: 5px;
  border: 1px solid var(--el-border-color);
  background: var(--el-fill-color-darker);
  cursor: pointer;
  transition: border-color 0.14s ease, background 0.14s ease;
}

.icon-pick-btn:hover {
  border-color: var(--el-color-primary);
  background: var(--el-fill-color);
}

.icon-picker {
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.icon-grid {
  display: grid;
  grid-template-columns: repeat(6, 1fr);
  gap: 4px;
}

.icon-cell {
  height: 34px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  padding: 0;
  border-radius: 6px;
  border: 1px solid transparent;
  background: transparent;
  cursor: pointer;
  transition: background 0.12s ease, border-color 0.12s ease, transform 0.08s ease;
}

.icon-cell:hover {
  background: var(--el-fill-color);
  border-color: var(--el-border-color);
}

.icon-cell.active {
  background: color-mix(in srgb, var(--el-color-primary) 16%, transparent);
  border-color: var(--el-color-primary);
}

.icon-picker-foot {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding-top: 6px;
  border-top: 1px solid var(--el-border-color-lighter);
}

/* ---------- 步骤编辑弹窗 ---------- */
.steps-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  font-size: 13px;
  font-weight: 600;
  margin: 4px 0 8px;
}

.steps-list {
  display: flex;
  flex-direction: column;
  gap: 6px;
  max-height: 320px;
  overflow-y: auto;
  padding: 6px;
  border: 1px solid var(--el-border-color-lighter);
  border-radius: 8px;
  background: var(--el-fill-color-darker);
}

.step-row {
  display: flex;
  align-items: center;
  gap: 6px;
}

.step-idx {
  flex: 0 0 18px;
  font-size: 12px;
  font-family: var(--font-mono);
  color: var(--el-text-color-secondary);
  text-align: right;
}

.step-input {
  flex: 1;
  min-width: 120px;
}
</style>

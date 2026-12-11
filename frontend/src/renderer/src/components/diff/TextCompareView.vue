<script setup lang="ts">
/**
 * Beyond Compare 风格双栏文本对比视图（Zero-Learning-Curve UX）：
 * - 顶部 BC 风格紧凑图标工具栏：显示过滤组（All / Diffs / Same / Context）+ `≈` 忽略次要差异 + 导航(F7/Shift+F7) + 规则 + 撤销重做 + 查找(Ctrl+F) + 刷新(F5)
 * - 左右分栏头部：各自独立的路径栏、浏览、从剪贴板打开（Open Clipboard）、编码与只读锁
 * - 最左侧缩略概览条（BC 标志性左侧 Thumbnail Map，点击直接跳转）+ 中缝常驻复制箭头（→/←）+ 缺侧斜线灰底空洞
 * - 右键上下文菜单（复制到右/左、手动对齐 Align With、编辑此行、复制行文本）
 * - 底部可折叠 Line Details 字符级对齐窗格 + BC 风格底部状态栏（差异计数 / 光标行号 / 编码与行尾）
 */
import { computed, nextTick, onBeforeUnmount, onMounted, ref, shallowRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { usePanelMessage } from '@renderer/composables/panelOverlays'
import {
  ArrowDown,
  ArrowUp,
  DocumentCopy,
  FolderOpened,
  Lock,
  Refresh,
  Search,
  Setting,
  Unlock
} from '@element-plus/icons-vue'
import type {
  AlignRow,
  DiffEncoding,
  DiffOpts,
  InlineSeg,
  ManualAnchor,
  TextAlignAlgo,
  TextDiffRes
} from '../../../../shared/diff'
import { inlineCharDetails } from '../../../../shared/textdiff'
import {
  applyBlockCopy,
  applyRowCopy,
  replaceLineText,
  rowSideText,
  UndoHistory,
  type TextPairSnapshot
} from '../../../../shared/diffEdit'
import { ENCODINGS, useDiff } from '../../composables/useDiff'
import { useDropSides } from '../../composables/useDiffDrop'
import { useTextDiffWorker } from './useTextDiffWorker'

const ElMessage = usePanelMessage()
const { t } = useI18n()

const emit = defineEmits<{
  (e: 'updateTitle', title: string): void
}>()

const props = defineProps<{
  pending?: { left: string; right: string; hex: boolean; seq: number } | null
  active?: boolean
}>()

const { pickFile, readFile, writeFile } = useDiff()
const { compute: computeDiff } = useTextDiffWorker()

// ---------- 基础状态 ----------
const left = ref('')
const right = ref('')
const leftPath = ref('')
const rightPath = ref('')
const leftEnc = ref('utf8')
const rightEnc = ref('utf8')
const leftEol = ref<'\n' | '\r\n'>('\n')
const rightEol = ref<'\n' | '\r\n'>('\n')
const leftReadOnly = ref(false)
const rightReadOnly = ref(false)

const enc = ref<DiffEncoding>('auto')
const algo = ref<TextAlignAlgo>('patience')
const ignoreSpace = ref(false)
const ignoreCase = ref(false)
const ignoreLeadingSpace = ref(false)
const ignoreTrailingSpace = ref(true)
const ignoreBlankLines = ref(false)
const ignoreRegex = ref('')
const anchors = ref<ManualAnchor[]>([])
const pendingAlignLeft = ref<number | null>(null)

/** BC 标志性显示过滤组：all / diffs / same / context(折叠相同区) */
type DisplayFilter = 'all' | 'diffs' | 'same' | 'context'
const displayFilter = ref<DisplayFilter>('context')
const ignoreMinor = ref(false)
const inlineView = ref(false)
const showLineDetails = ref(true)
const binaryHint = ref('')
const tooLargeHint = ref('')
const dirty = ref(false)

const result = shallowRef<TextDiffRes | null>(null)
const busy = ref(false)
const showEditors = ref(true)

// ---------- 快捷查找（Ctrl+F） ----------
const showFind = ref(false)
const findQuery = ref('')
const findInputRef = ref<HTMLInputElement | null>(null)
const findHits = computed<number[]>(() => {
  const q = findQuery.value.trim().toLowerCase()
  if (!q || !display.value.length) return []
  const out: number[] = []
  display.value.forEach((item, idx) => {
    if (item.kind !== 'row' || !item.row) return
    const lt = rowSideText(item.row, 'left').toLowerCase()
    const rt = rowSideText(item.row, 'right').toLowerCase()
    if (lt.includes(q) || rt.includes(q)) out.push(idx)
  })
  return out
})
const findIdx = ref(0)

function openFind(): void {
  showFind.value = true
  void nextTick(() => findInputRef.value?.focus())
}

function jumpFind(delta: number): void {
  const hits = findHits.value
  if (!hits.length) return
  findIdx.value = (findIdx.value + delta + hits.length) % hits.length
  const dispIdx = hits[findIdx.value]
  scrollToDisplayIndex(dispIdx)
  const item = display.value[dispIdx]
  if (item?.kind === 'row' && item.ri !== undefined) {
    activeRi.value = item.ri
    flashRi.value = item.ri
    setTimeout(() => {
      if (flashRi.value === item.ri) flashRi.value = -1
    }, 900)
  }
}

// ---------- Undo / Redo ----------
const history = new UndoHistory<TextPairSnapshot>(60)
const canUndo = ref(false)
const canRedo = ref(false)

function syncHistoryFlags(): void {
  canUndo.value = history.canUndo
  canRedo.value = history.canRedo
}

function pushUndoSnapshot(): void {
  history.push({ left: left.value, right: right.value })
  syncHistoryFlags()
}

async function doUndo(): Promise<void> {
  const prev = history.undo({ left: left.value, right: right.value })
  if (!prev) return
  left.value = prev.left
  right.value = prev.right
  syncHistoryFlags()
  dirty.value = true
  await runDiff()
}

async function doRedo(): Promise<void> {
  const next = history.redo({ left: left.value, right: right.value })
  if (!next) return
  left.value = next.left
  right.value = next.right
  syncHistoryFlags()
  dirty.value = true
  await runDiff()
}

// ---------- 差异判定 ----------
function effDiffRow(row: AlignRow): boolean {
  if (row.op === 'same') return false
  if (row.op === 'minor' && ignoreMinor.value) return false
  return true
}

const liveBlocks = computed<number[]>(() => {
  const r = result.value
  if (!r) return []
  const set = new Set<number>()
  r.rows.forEach((row) => {
    if (row.block !== null && effDiffRow(row)) set.add(row.block)
  })
  return [...set].sort((a, b) => a - b)
})

// ---------- 显示列表（支持 BC 四态过滤：All / Diffs / Same / Context） ----------
interface DispItem {
  kind: 'row' | 'fold' | 'head'
  row?: AlignRow
  ri?: number
  hidden?: number
  block?: number
  chg?: number
  adds?: number
  dels?: number
}

const expanded = ref(new Set<number>())
const FOLD_THRESHOLD = 8

const display = computed<DispItem[]>(() => {
  const r = result.value
  if (!r) return []
  const items: DispItem[] = []
  const rows = r.rows
  const f = displayFilter.value
  const folding = f === 'context'

  const blockStats = new Map<number, { chg: number; adds: number; dels: number }>()
  for (const x of rows) {
    if (x.block === null) continue
    let st = blockStats.get(x.block)
    if (!st) {
      st = { chg: 0, adds: 0, dels: 0 }
      blockStats.set(x.block, st)
    }
    if (x.op === 'changed' || x.op === 'minor') st.chg += 1
    else if (x.op === 'only-right') st.adds += 1
    else if (x.op === 'only-left') st.dels += 1
  }

  let i = 0
  let openBlock = -1
  while (i < rows.length) {
    const row = rows[i]
    if (f === 'diffs' && !effDiffRow(row)) {
      i += 1
      continue
    }
    if (f === 'same' && effDiffRow(row)) {
      i += 1
      continue
    }
    if (folding && row.op === 'same') {
      let j = i
      while (j < rows.length && rows[j].op === 'same') j += 1
      const run = j - i
      if (run > FOLD_THRESHOLD && !expanded.value.has(i)) {
        for (let k = i; k < i + 3; k += 1) items.push({ kind: 'row', row: rows[k], ri: k })
        items.push({ kind: 'fold', ri: i, hidden: run - 6 })
        i = j - 3
        continue
      }
    }
    if (f !== 'same' && effDiffRow(row) && row.block !== null && row.block !== openBlock) {
      openBlock = row.block
      const st = blockStats.get(row.block) ?? { chg: 0, adds: 0, dels: 0 }
      items.push({ kind: 'head', block: row.block, chg: st.chg, adds: st.adds, dels: st.dels })
    }
    items.push({ kind: 'row', row, ri: i })
    i += 1
  }
  return items
})

function expandFold(ri: number): void {
  const next = new Set(expanded.value)
  next.add(ri)
  expanded.value = next
}

// ---------- 虚拟滚动 ----------
const ROW_H = 24
const OVERSCAN = 16
const sbsBox = ref<HTMLElement | null>(null)
const inlineBox = ref<HTMLElement | null>(null)
const scrollTop = ref(0)
const viewportH = ref(520)
const inlineScrollTop = ref(0)

const totalHeight = computed(() => display.value.length * ROW_H)
const visStart = computed(() => Math.max(0, Math.floor(scrollTop.value / ROW_H) - OVERSCAN))
const visEnd = computed(() =>
  Math.min(display.value.length, Math.ceil((scrollTop.value + viewportH.value) / ROW_H) + OVERSCAN)
)
const visibleItems = computed(() => display.value.slice(visStart.value, visEnd.value))
const offsetY = computed(() => visStart.value * ROW_H)

const vpStyle = computed(() => {
  const total = totalHeight.value
  if (total <= 0) return { top: '0%', height: '100%' }
  const topPct = Math.min(100, (scrollTop.value / total) * 100)
  const hPct = Math.min(100, Math.max(2, (viewportH.value / total) * 100))
  return { top: `${topPct}%`, height: `${hPct}%` }
})

function onBoxScroll(): void {
  const box = sbsBox.value
  if (!box) return
  scrollTop.value = box.scrollTop
  if (box.clientHeight > 0) viewportH.value = box.clientHeight
}

function onInlineScroll(): void {
  const box = inlineBox.value
  if (!box) return
  inlineScrollTop.value = box.scrollTop
  if (box.clientHeight > 0) viewportH.value = box.clientHeight
}

function scrollToDisplayIndex(idx: number): void {
  const box = sbsBox.value
  if (!box || idx < 0) return
  const targetTop = Math.max(0, idx * ROW_H - Math.floor(box.clientHeight / 2) + ROW_H)
  box.scrollTop = targetTop
  scrollTop.value = targetTop
}

// ---------- 活动行 & Line Details ----------
const activeRi = ref<number>(-1)

const activeRow = computed<AlignRow | null>(() => {
  const r = result.value
  if (!r || !r.rows.length) return null
  if (activeRi.value >= 0 && activeRi.value < r.rows.length) return r.rows[activeRi.value]
  const firstDiff = r.rows.find((row) => effDiffRow(row))
  return firstDiff ?? r.rows[0]
})

const lineDetails = computed(() => {
  const row = activeRow.value
  if (!row) return null
  const lText = rowSideText(row, 'left')
  const rText = rowSideText(row, 'right')
  const details = inlineCharDetails(lText, rText, ignoreCase.value)
  return {
    leftNo: row.left?.no ?? null,
    rightNo: row.right?.no ?? null,
    op: row.op,
    left: details.left,
    right: details.right
  }
})

function selectRow(ri: number): void {
  activeRi.value = ri
  closeCtxMenu()
}

// ---------- 右键上下文菜单（BC 肌肉记忆操作） ----------
const ctxMenu = ref<{ x: number; y: number; ri: number; side: 'left' | 'right'; row: AlignRow } | null>(null)

function openCtxMenu(e: MouseEvent, row: AlignRow, ri: number, side: 'left' | 'right'): void {
  e.preventDefault()
  activeRi.value = ri
  ctxMenu.value = { x: e.clientX, y: e.clientY, ri, side, row }
}

function closeCtxMenu(): void {
  ctxMenu.value = null
}

async function copyCellText(row: AlignRow, side: 'left' | 'right'): Promise<void> {
  const text = rowSideText(row, side)
  try {
    if (window.api?.win?.writeClipboard) await window.api.win.writeClipboard(text)
    else await navigator.clipboard.writeText(text)
  } catch {
    /* ignore */
  }
  closeCtxMenu()
}

// ---------- 窗格内双击直接编辑 ----------
const editingCell = ref<{ ri: number; side: 'left' | 'right'; lineNo: number } | null>(null)
const editingDraft = ref('')
const editInputRef = ref<HTMLInputElement | HTMLInputElement[] | null>(null)

function startInlineEdit(row: AlignRow, ri: number, side: 'left' | 'right'): void {
  if ((side === 'left' && leftReadOnly.value) || (side === 'right' && rightReadOnly.value)) return
  const cell = side === 'left' ? row.left : row.right
  if (!cell) return
  activeRi.value = ri
  editingCell.value = { ri, side, lineNo: cell.no }
  editingDraft.value = rowSideText(row, side)
  void nextTick(() => {
    const raw = editInputRef.value
    const el = Array.isArray(raw) ? raw[0] : raw
    if (el && typeof el.focus === 'function') {
      el.focus()
      el.select()
    }
  })
}

async function commitInlineEdit(): Promise<void> {
  const ed = editingCell.value
  if (!ed) return
  editingCell.value = null
  const r = result.value
  const row = r?.rows[ed.ri]
  const prevText = row ? rowSideText(row, ed.side) : ''
  if (editingDraft.value === prevText) return

  pushUndoSnapshot()
  if (ed.side === 'left') {
    left.value = replaceLineText(left.value, leftEol.value, ed.lineNo, editingDraft.value)
  } else {
    right.value = replaceLineText(right.value, rightEol.value, ed.lineNo, editingDraft.value)
  }
  dirty.value = true
  await runDiff()
}

function cancelInlineEdit(): void {
  editingCell.value = null
}

// ---------- 手动对齐（Align With） ----------
function onAlignAction(row: AlignRow): void {
  if (pendingAlignLeft.value === null) {
    if (!row.left) return
    pendingAlignLeft.value = row.left.no
    return
  }
  if (!row.right) return
  const leftLine = pendingAlignLeft.value
  const rightLine = row.right.no
  pendingAlignLeft.value = null
  anchors.value = [
    ...anchors.value.filter((a) => a.leftLine !== leftLine && a.rightLine !== rightLine),
    { leftLine, rightLine }
  ]
  void runDiff()
}

function clearAnchors(): void {
  pendingAlignLeft.value = null
  if (anchors.value.length === 0) return
  anchors.value = []
  void runDiff()
}

// ---------- 复制到对侧 ----------
function canCopyTo(row: AlignRow, dir: 'l' | 'r'): boolean {
  if (!effDiffRow(row)) return false
  if (dir === 'r') return !!row.left && !rightReadOnly.value
  return !!row.right && !leftReadOnly.value
}

async function rowCopy(ri: number, dir: 'l' | 'r'): Promise<void> {
  const r = result.value
  if (!r) return
  const row = r.rows[ri]
  if (!row || !canCopyTo(row, dir)) return
  pushUndoSnapshot()
  const next = applyRowCopy(left.value, right.value, leftEol.value, rightEol.value, r.rows, ri, dir)
  left.value = next.left
  right.value = next.right
  dirty.value = true
  await runDiff()
}

async function blockCopy(block: number, dir: 'l' | 'r'): Promise<void> {
  const r = result.value
  if (!r) return
  pushUndoSnapshot()
  const next = applyBlockCopy(left.value, right.value, leftEol.value, rightEol.value, r.rows, block, dir, canCopyTo)
  left.value = next.left
  right.value = next.right
  dirty.value = true
  await runDiff()
}

// ---------- 对比（Web Worker 异步计算） ----------
const curOpts = computed<DiffOpts>(() => ({
  ignoreSpace: ignoreSpace.value,
  ignoreCase: ignoreCase.value,
  algo: algo.value,
  ignoreLeadingSpace: ignoreLeadingSpace.value,
  ignoreTrailingSpace: ignoreTrailingSpace.value,
  ignoreBlankLines: ignoreBlankLines.value,
  ignoreRegex: ignoreRegex.value.trim() || undefined,
  anchors: anchors.value.length > 0 ? anchors.value : undefined
}))

async function runDiff(): Promise<void> {
  const res = await computeDiff(left.value, right.value, curOpts.value)
  if (!res) return
  result.value = res
  expanded.value = new Set()
  if (cur.value >= liveBlocks.value.length) cur.value = Math.max(0, liveBlocks.value.length - 1)
  if (activeRi.value >= res.rows.length) activeRi.value = -1
}

async function run(): Promise<void> {
  if (busy.value) return
  busy.value = true
  try {
    await nextTick()
    await runDiff()
    cur.value = 0
    activeRi.value = -1
    showEditors.value = false
    void nextTick(() => {
      if (sbsBox.value) {
        sbsBox.value.scrollTop = 0
        scrollTop.value = 0
        if (sbsBox.value.clientHeight > 0) viewportH.value = sbsBox.value.clientHeight
      }
    })
  } finally {
    busy.value = false
  }
}

async function reloadFiles(): Promise<void> {
  const jobs: Promise<boolean>[] = []
  if (leftPath.value) jobs.push(openFromPath('left', leftPath.value))
  if (rightPath.value) jobs.push(openFromPath('right', rightPath.value))
  if (jobs.length) await Promise.all(jobs)
  await run()
}

async function openClipboard(side: 'left' | 'right'): Promise<void> {
  try {
    const clip = window.api?.win?.readClipboard
      ? await window.api.win.readClipboard()
      : await navigator.clipboard.readText()
    if (side === 'left') {
      left.value = clip
      leftPath.value = ''
      leftEol.value = clip.includes('\r\n') ? '\r\n' : '\n'
    } else {
      right.value = clip
      rightPath.value = ''
      rightEol.value = clip.includes('\r\n') ? '\r\n' : '\n'
    }
    if (left.value || right.value) await run()
  } catch {
    ElMessage.warning(t('diffUi.clipboardFailed'))
  }
}

let regexTimer: ReturnType<typeof setTimeout> | null = null
watch([ignoreSpace, ignoreCase, algo, ignoreLeadingSpace, ignoreTrailingSpace, ignoreBlankLines], () => {
  if (result.value) void runDiff()
})
watch(ignoreRegex, () => {
  if (!result.value) return
  if (regexTimer) clearTimeout(regexTimer)
  regexTimer = setTimeout(() => void runDiff(), 200)
})

// ---------- 导航 ----------
const cur = ref(0)
const flashRi = ref(-1)

function jumpToBlock(block: number): void {
  const lb = liveBlocks.value
  const k = lb.indexOf(block)
  if (k >= 0) cur.value = k
  const idx = display.value.findIndex(
    (x) => x.kind === 'row' && x.row && x.row.block === block && effDiffRow(x.row)
  )
  if (idx < 0) return
  const item = display.value[idx]
  scrollToDisplayIndex(idx)
  const ri = item.ri ?? -1
  activeRi.value = ri
  flashRi.value = ri
  setTimeout(() => {
    if (flashRi.value === ri) flashRi.value = -1
  }, 1000)
}

function navBlock(delta: number): void {
  const lb = liveBlocks.value
  if (!lb.length) return
  cur.value = (cur.value + delta + lb.length) % lb.length
  jumpToBlock(lb[cur.value])
}

// ---------- BC 快捷键（仅当前激活会话标签响应） ----------
function onKeyDown(e: KeyboardEvent): void {
  if (props.active === false || e.defaultPrevented) return
  const tag = (e.target as HTMLElement | null)?.tagName
  const inInput = tag === 'INPUT' || tag === 'TEXTAREA'

  if (e.key === 'F5') {
    e.preventDefault()
    void reloadFiles()
    return
  }
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'f') {
    e.preventDefault()
    openFind()
    return
  }
  if (!result.value) return

  if (e.key === 'F7' || (e.altKey && (e.key === 'ArrowDown' || e.key === 'ArrowUp'))) {
    e.preventDefault()
    const up = e.key === 'ArrowUp' || e.shiftKey
    navBlock(up ? -1 : 1)
    return
  }
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 's') {
    e.preventDefault()
    void save()
    return
  }
  if (inInput) return
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'z' && !e.shiftKey) {
    e.preventDefault()
    void doUndo()
    return
  }
  if (
    (e.ctrlKey || e.metaKey) &&
    (e.key.toLowerCase() === 'y' || (e.shiftKey && e.key.toLowerCase() === 'z'))
  ) {
    e.preventDefault()
    void doRedo()
    return
  }
  if (e.altKey && (e.key === 'ArrowRight' || e.key === 'ArrowLeft') && activeRi.value >= 0) {
    e.preventDefault()
    void rowCopy(activeRi.value, e.key === 'ArrowRight' ? 'r' : 'l')
  }
}

// ---------- 左侧缩略概览条（BC 标志性 Thumbnail Map） ----------
interface MapMark {
  kind: 'add' | 'del' | 'mixed' | 'minor'
  top: string
  height: string
  block: number
}
const blockMarks = computed<MapMark[]>(() => {
  const r = result.value
  if (!r || !r.rows.length) return []
  const total = r.rows.length
  const per = new Map<number, { first: number; last: number; kinds: Set<string> }>()
  r.rows.forEach((row, i) => {
    if (row.block === null || !effDiffRow(row)) return
    let e = per.get(row.block)
    if (!e) {
      e = { first: i, last: i, kinds: new Set() }
      per.set(row.block, e)
    }
    e.last = i
    e.kinds.add(row.op)
  })
  return [...per.entries()].map(([block, e]) => {
    const kinds = e.kinds
    let kind: MapMark['kind']
    if (kinds.has('changed') || (kinds.has('only-left') && kinds.has('only-right'))) kind = 'mixed'
    else if (kinds.has('minor')) kind = 'minor'
    else if (kinds.has('only-right')) kind = 'add'
    else kind = 'del'
    return {
      kind,
      block,
      top: `${(e.first / total) * 100}%`,
      height: `${Math.max(0.8, ((e.last - e.first + 1) / total) * 100)}%`
    }
  })
})

// ---------- 内联视图 ----------
interface InlineItem {
  no: number
  pm: string
  segs: InlineSeg[]
  cls: string
  minor: boolean
}
const inlineItems = computed<InlineItem[]>(() => {
  const r = result.value
  if (!r) return []
  const out: InlineItem[] = []
  r.rows.forEach((row) => {
    if (displayFilter.value === 'diffs' && !effDiffRow(row)) return
    if (displayFilter.value === 'same' && effDiffRow(row)) return
    if (row.op === 'same') {
      out.push({ no: row.left?.no ?? 0, pm: '', segs: row.left?.segs ?? [], cls: '', minor: false })
    } else if (row.op === 'changed' || row.op === 'minor') {
      const minor = row.op === 'minor'
      out.push({ no: row.left?.no ?? 0, pm: '−', segs: row.left?.segs ?? [], cls: 'il-del', minor })
      out.push({ no: row.right?.no ?? 0, pm: '+', segs: row.right?.segs ?? [], cls: 'il-add', minor })
    } else if (row.op === 'only-left') {
      out.push({ no: row.left?.no ?? 0, pm: '−', segs: row.left?.segs ?? [], cls: 'il-del', minor: false })
    } else if (row.op === 'only-right') {
      out.push({ no: row.right?.no ?? 0, pm: '+', segs: row.right?.segs ?? [], cls: 'il-add', minor: false })
    }
  })
  return out
})

const inlineTotalH = computed(() => inlineItems.value.length * ROW_H)
const inlineStart = computed(() => Math.max(0, Math.floor(inlineScrollTop.value / ROW_H) - OVERSCAN))
const inlineEnd = computed(() =>
  Math.min(inlineItems.value.length, Math.ceil((inlineScrollTop.value + viewportH.value) / ROW_H) + OVERSCAN)
)
const inlineVisible = computed(() => inlineItems.value.slice(inlineStart.value, inlineEnd.value))
const inlineOffsetY = computed(() => inlineStart.value * ROW_H)

// ---------- 打开文件 / 自动对比 ----------
function baseName(p: string): string {
  if (!p) return ''
  const c = p.replace(/[\\/]+$/, '')
  return c.slice(Math.max(c.lastIndexOf('/'), c.lastIndexOf('\\')) + 1) || p
}

function updateTabTitle(): void {
  if (leftPath.value && rightPath.value) {
    const l = baseName(leftPath.value)
    const r = baseName(rightPath.value)
    emit('updateTitle', l === r ? l : `${l} ⇄ ${r}`)
  } else if (leftPath.value || rightPath.value) {
    emit('updateTitle', baseName(leftPath.value || rightPath.value))
  }
}

async function openFromPath(side: 'left' | 'right', path: string): Promise<boolean> {
  const res = await readFile({ path, encoding: enc.value })
  if (!res.ok) {
    ElMessage.warning(t('diffUi.readFailed', { error: res.error ?? '' }))
    return false
  }
  if (res.kind === 'binary') {
    binaryHint.value = t('diffUi.binaryHint', { path })
    return false
  }
  binaryHint.value = ''
  tooLargeHint.value = res.tooLarge ? t('diffUi.tooLargeHint') : ''
  const text = res.text ?? ''
  if (side === 'left') {
    leftPath.value = path
    left.value = text
    leftEnc.value = res.encoding
    leftEol.value = text.includes('\r\n') ? '\r\n' : '\n'
  } else {
    rightPath.value = path
    right.value = text
    rightEnc.value = res.encoding
    rightEol.value = text.includes('\r\n') ? '\r\n' : '\n'
  }
  history.clear()
  syncHistoryFlags()
  anchors.value = []
  pendingAlignLeft.value = null
  updateTabTitle()
  return true
}

async function openFile(side: 'left' | 'right'): Promise<void> {
  const picked = await pickFile(side === 'left' ? t('diffUi.pickLeftText') : t('diffUi.pickRightText'))
  if (!picked.ok) return
  const ok = await openFromPath(side, picked.path!)
  if (ok && leftPath.value && rightPath.value) await run()
}

async function onPathInput(side: 'left' | 'right'): Promise<void> {
  const p = side === 'left' ? leftPath.value.trim() : rightPath.value.trim()
  if (!p) return
  const ok = await openFromPath(side, p)
  if (ok && leftPath.value && rightPath.value) await run()
}

function swapSides(): void {
  ;[left.value, right.value] = [right.value, left.value]
  ;[leftPath.value, rightPath.value] = [rightPath.value, leftPath.value]
  ;[leftEnc.value, rightEnc.value] = [rightEnc.value, leftEnc.value]
  ;[leftEol.value, rightEol.value] = [rightEol.value, leftEol.value]
  ;[leftReadOnly.value, rightReadOnly.value] = [rightReadOnly.value, leftReadOnly.value]
  anchors.value = anchors.value.map((a) => ({ leftLine: a.rightLine, rightLine: a.leftLine }))
  pendingAlignLeft.value = null
  updateTabTitle()
  if (result.value) void runDiff()
}

async function save(): Promise<void> {
  if (!dirty.value) {
    ElMessage.info(t('diffUi.noDirtyToSave'))
    return
  }
  const jobs: Promise<{ ok: boolean; error?: string }>[] = []
  if (leftPath.value && !leftReadOnly.value) {
    jobs.push(writeFile({ path: leftPath.value, content: left.value, encoding: leftEnc.value }))
  }
  if (rightPath.value && !rightReadOnly.value) {
    jobs.push(writeFile({ path: rightPath.value, content: right.value, encoding: rightEnc.value }))
  }
  if (!jobs.length) {
    ElMessage.warning(t('diffUi.noFilePathToSave'))
    return
  }
  const res = await Promise.all(jobs)
  const failed = res.filter((x) => !x.ok)
  if (failed.length) {
    ElMessage.error(t('diffUi.saveFailed', { error: failed[0].error ?? t('terminal.unknownError') }))
    return
  }
  dirty.value = false
  ElMessage.success(t('diffUi.savedToFile'))
}

const { overLeft, overRight, onDragOver: onDropOver, onDragLeave, onDrop: onDropFiles } = useDropSides(
  async (side, paths) => {
    const first = paths[0]
    const second = paths.length > 1 ? paths[1] : null
    const ok1 = await openFromPath(side, first)
    let ok2 = true
    if (second) ok2 = await openFromPath(side === 'left' ? 'right' : 'left', second)
    if (ok1 && ok2 && (leftPath.value && rightPath.value)) await run()
  }
)

let lastSeq = -1
async function consumePending(): Promise<void> {
  const p = props.pending
  if (!p || p.seq === lastSeq || p.hex) return
  lastSeq = p.seq
  const [okL, okR] = await Promise.all([openFromPath('left', p.left), openFromPath('right', p.right)])
  if (okL && okR) await run()
}
watch(
  () => props.pending,
  () => void consumePending()
)
function onWindowResize(): void {
  if (sbsBox.value && sbsBox.value.clientHeight > 0) viewportH.value = sbsBox.value.clientHeight
  else if (inlineBox.value && inlineBox.value.clientHeight > 0) viewportH.value = inlineBox.value.clientHeight
}

onMounted(() => {
  void consumePending()
  window.addEventListener('keydown', onKeyDown)
  window.addEventListener('click', closeCtxMenu)
  window.addEventListener('resize', onWindowResize)
})
onBeforeUnmount(() => {
  window.removeEventListener('keydown', onKeyDown)
  window.removeEventListener('click', closeCtxMenu)
  window.removeEventListener('resize', onWindowResize)
  if (regexTimer) clearTimeout(regexTimer)
})
</script>

<template>
  <div class="bc-text-root">
    <!-- 现代化紧凑工具栏 -->
    <div class="opts-row bc-toolbar">
      <div class="tb-group">
        <el-button type="primary" size="small" :loading="busy" @click="run">
          {{ t('diffUi.compare') }}
        </el-button>
        <el-button size="small" plain :icon="Refresh" title="F5" @click="reloadFiles" />
      </div>

      <span class="tb-sep" />

      <!-- 显示过滤组：全部 / 仅差异 / 仅相同 / 折叠相同 + 忽略次要差异 -->
      <div class="tb-group">
        <el-radio-group v-model="displayFilter" size="small" class="bc-filter-grp">
          <el-radio-button value="all" :title="t('diffUi.bcFilterAll')">{{ t('diffUi.bcFilterAll') }}</el-radio-button>
          <el-radio-button value="diffs" :title="t('diffUi.bcFilterDiffs')">{{ t('diffUi.bcFilterDiffs') }}</el-radio-button>
          <el-radio-button value="same" :title="t('diffUi.bcFilterSame')">{{ t('diffUi.bcFilterSame') }}</el-radio-button>
          <el-radio-button value="context" :title="t('diffUi.foldSame')">{{ t('diffUi.foldSame') }}</el-radio-button>
        </el-radio-group>
        <button
          type="button"
          class="bc-toggle-btn"
          :class="{ active: ignoreMinor }"
          :title="t('diffUi.ignoreMinor')"
          @click="ignoreMinor = !ignoreMinor"
        >
          ≈ {{ t('diffUi.ignoreMinor') }}
        </button>
      </div>

      <span class="tb-sep" />

      <!-- 差异导航 + 实时增删计数 -->
      <div class="tb-group">
        <div class="nav-pill">
          <button
            type="button"
            class="nav-pill-btn"
            :disabled="!liveBlocks.length"
            title="Shift+F7 / Alt+Up"
            @click="navBlock(-1)"
          >
            <el-icon :size="12"><ArrowUp /></el-icon>
          </button>
          <span class="nav-count mono">
            {{
              !result
                ? '0 / 0'
                : liveBlocks.length === 0
                  ? t('diffUi.noDiff')
                  : `${cur + 1} / ${liveBlocks.length}`
            }}
          </span>
          <button
            type="button"
            class="nav-pill-btn"
            :disabled="!liveBlocks.length"
            title="F7 / Alt+Down"
            @click="navBlock(1)"
          >
            <el-icon :size="12"><ArrowDown /></el-icon>
          </button>
        </div>

        <div v-if="result" class="diff-summary-pills mono">
          <span class="sum-pill is-del">−{{ result.del }}</span>
          <span class="sum-pill is-add">+{{ result.add }}</span>
        </div>
      </div>

      <!-- 右侧视图、规则与编辑动作 -->
      <div class="tb-right">
        <el-popover placement="bottom-end" :width="290" trigger="click">
          <template #reference>
            <el-button size="small" text :icon="Setting">{{ t('diffUi.rulesBtn') }}</el-button>
          </template>
          <div class="rules-pop">
            <div class="rules-label">{{ t('diffUi.bcAlgoLabel') }}</div>
            <el-select v-model="algo" size="small" style="width: 100%">
              <el-option value="patience" :label="t('diffUi.algoPatience')" />
              <el-option value="myers" :label="t('diffUi.algoMyers')" />
              <el-option value="unaligned" :label="t('diffUi.algoUnaligned')" />
            </el-select>
            <div class="rules-label">{{ t('diffUi.bcEncodingLabel') }}</div>
            <el-select v-model="enc" size="small" style="width: 100%">
              <el-option v-for="e in ENCODINGS" :key="e.value" :value="e.value" :label="e.label" />
            </el-select>
            <el-checkbox v-model="ignoreSpace" size="small">{{ t('diffUi.ignoreSpace') }}</el-checkbox>
            <el-checkbox v-model="ignoreCase" size="small">{{ t('diffUi.ignoreCase') }}</el-checkbox>
            <el-checkbox v-model="ignoreLeadingSpace" size="small" :disabled="ignoreSpace">{{ t('diffUi.ignoreLeadingSpace') }}</el-checkbox>
            <el-checkbox v-model="ignoreTrailingSpace" size="small" :disabled="ignoreSpace">{{ t('diffUi.ignoreTrailingSpace') }}</el-checkbox>
            <el-checkbox v-model="ignoreBlankLines" size="small">{{ t('diffUi.ignoreBlankLines') }}</el-checkbox>
            <div class="rules-label">{{ t('diffUi.ignoreRegexLabel') }}</div>
            <el-input v-model="ignoreRegex" size="small" class="mono" clearable :placeholder="t('diffUi.ignoreRegexPlaceholder')" />
            <div v-if="anchors.length" class="rules-anchors">
              <span>{{ t('diffUi.alignActiveCount', { count: anchors.length }) }}</span>
              <el-button size="small" text type="danger" @click="clearAnchors">{{ t('diffUi.alignClearAll') }}</el-button>
            </div>
          </div>
        </el-popover>

        <el-button size="small" text :icon="Search" title="Ctrl+F" @click="openFind" />
        <el-button
          size="small"
          :type="showEditors ? 'primary' : 'default'"
          :plain="showEditors"
          :text="!showEditors"
          @click="showEditors = !showEditors"
        >
          {{ showEditors ? t('diffUi.collapseEditors') : t('diffUi.editSource') }}
        </el-button>
        <el-checkbox v-model="inlineView" size="small" class="inline-chk">{{ t('diffUi.inlineView') }}</el-checkbox>

        <span class="tb-sep" />

        <el-button size="small" text :disabled="!canUndo" title="Ctrl+Z" @click="doUndo">{{ t('diffUi.undo') }}</el-button>
        <el-button size="small" text :disabled="!canRedo" title="Ctrl+Y" @click="doRedo">{{ t('diffUi.redo') }}</el-button>
        <el-button size="small" :type="dirty ? 'primary' : 'default'" :plain="dirty" :text="!dirty" :disabled="!dirty" title="Ctrl+S" @click="save">
          {{ t('diffUi.save') }}{{ dirty ? '*' : '' }}
        </el-button>
      </div>
    </div>

    <!-- 快捷查找栏 -->
    <div v-if="showFind" class="find-bar">
      <input
        ref="findInputRef"
        v-model="findQuery"
        class="find-input mono"
        :placeholder="t('diffUi.findPlaceholder')"
        @keydown.enter.prevent="jumpFind(1)"
        @keydown.esc.prevent="showFind = false"
      />
      <span class="find-stat">{{ findHits.length ? `${findIdx + 1} / ${findHits.length}` : '0' }}</span>
      <el-button size="small" text :icon="ArrowUp" :disabled="!findHits.length" @click="jumpFind(-1)" />
      <el-button size="small" text :icon="ArrowDown" :disabled="!findHits.length" @click="jumpFind(1)" />
      <el-button size="small" text @click="showFind = false">✕</el-button>
    </div>

    <!-- BC 风格一体化分栏路径头（与下方缩略条/左栏/中缝/右栏共用同一垂直结构线） -->
    <div class="path-row bc-pane-headers">
      <span class="hdr-map-cap" />
      <div class="pane-hdr" :class="{ 'drop-over': overLeft }">
        <span class="pane-badge is-left">L</span>
        <el-input
          v-model="leftPath"
          size="small"
          class="path-input"
          :placeholder="t('diffUi.leftFilePlaceholder')"
          clearable
          @change="onPathInput('left')"
          @dragover="onDropOver('left', $event)"
          @dragleave="onDragLeave('left')"
          @drop="onDropFiles('left', $event)"
        />
        <span class="hdr-acts">
          <button class="hdr-ico-btn" :title="t('diffUi.pickLeftText')" @click="openFile('left')">
            <el-icon><FolderOpened /></el-icon>
          </button>
          <button class="hdr-ico-btn" :title="t('diffUi.openClipboard')" @click="openClipboard('left')">
            <el-icon><DocumentCopy /></el-icon>
          </button>
          <button
            class="hdr-ico-btn"
            :class="{ locked: leftReadOnly }"
            :title="t('diffUi.toggleReadOnly')"
            @click="leftReadOnly = !leftReadOnly"
          >
            <el-icon><Lock v-if="leftReadOnly" /><Unlock v-else /></el-icon>
          </button>
        </span>
      </div>
      <span class="hdr-gap-cap">
        <button class="swap-btn" :title="t('diffUi.swapSides')" @click="swapSides">⇄</button>
      </span>
      <div class="pane-hdr" :class="{ 'drop-over': overRight }">
        <span class="pane-badge is-right">R</span>
        <el-input
          v-model="rightPath"
          size="small"
          class="path-input"
          :placeholder="t('diffUi.rightFilePlaceholder')"
          clearable
          @change="onPathInput('right')"
          @dragover="onDropOver('right', $event)"
          @dragleave="onDragLeave('right')"
          @drop="onDropFiles('right', $event)"
        />
        <span class="hdr-acts">
          <button class="hdr-ico-btn" :title="t('diffUi.pickRightText')" @click="openFile('right')">
            <el-icon><FolderOpened /></el-icon>
          </button>
          <button class="hdr-ico-btn" :title="t('diffUi.openClipboard')" @click="openClipboard('right')">
            <el-icon><DocumentCopy /></el-icon>
          </button>
          <button
            class="hdr-ico-btn"
            :class="{ locked: rightReadOnly }"
            :title="t('diffUi.toggleReadOnly')"
            @click="rightReadOnly = !rightReadOnly"
          >
            <el-icon><Lock v-if="rightReadOnly" /><Unlock v-else /></el-icon>
          </button>
        </span>
      </div>
    </div>

    <div v-if="showEditors" class="editors" :class="{ 'is-full': !result }">
      <div class="editor-card" :class="{ 'drop-over': overLeft }">
        <el-input
          v-model="left"
          type="textarea"
          :rows="result ? 6 : 16"
          resize="none"
          class="mono editor-textarea"
          :placeholder="t('diffUi.leftEditorPlaceholder')"
        />
      </div>
      <div class="editor-card" :class="{ 'drop-over': overRight }">
        <el-input
          v-model="right"
          type="textarea"
          :rows="result ? 6 : 16"
          resize="none"
          class="mono editor-textarea"
          :placeholder="t('diffUi.rightEditorPlaceholder')"
        />
      </div>
    </div>

    <div v-if="binaryHint" class="hint warn pad-h">{{ binaryHint }}</div>
    <div v-if="tooLargeHint" class="hint warn pad-h">{{ tooLargeHint }}</div>
    <div v-if="pendingAlignLeft !== null" class="align-banner">
      <span>{{ t('diffUi.alignPairRight', { line: pendingAlignLeft }) }}</span>
      <el-button size="small" text @click="pendingAlignLeft = null">{{ t('diffUi.alignCancel') }}</el-button>
    </div>

    <!-- BC 风格主体对比区：最左侧缩略概览条 + 虚拟双栏视图 -->
    <div v-if="result && !inlineView" class="sbs-wrap">
      <!-- 左侧缩略概览条（Beyond Compare 标志性左侧布局） -->
      <div class="sbs-map">
        <div
          v-for="m in blockMarks"
          :key="m.block"
          class="map-mark"
          :class="`mk-${m.kind}`"
          :style="{ top: m.top, height: m.height }"
          :title="t('diffUi.jumpToBlock', { index: m.block + 1 })"
          @click="jumpToBlock(m.block)"
        />
        <div class="map-vp" :style="vpStyle" />
      </div>

      <div ref="sbsBox" class="sbs-box" @scroll.passive="onBoxScroll">
        <div v-if="display.length === 0" class="hint" style="padding: 12px">
          {{ displayFilter === 'diffs' ? t('diffUi.noDiffLines') : t('diffUi.empty') }}
        </div>
        <div v-else class="v-spacer" :style="{ height: `${totalHeight}px` }">
          <div class="v-window" :style="{ transform: `translateY(${offsetY}px)` }">
            <template
              v-for="item in visibleItems"
              :key="item.kind === 'row' ? `r${item.ri}` : item.kind === 'fold' ? `f${item.ri}` : `h${item.block}`"
            >
              <div v-if="item.kind === 'head'" class="sbs-row head-row">
                <span class="h-title">
                  {{ t('diffUi.blockTitle', { index: (item.block ?? 0) + 1 })
                  }}<template v-if="item.chg">{{ t('diffUi.blockChanged', { count: item.chg }) }}</template
                  ><template v-if="item.dels"> · −{{ item.dels }}</template
                  ><template v-if="item.adds"> · +{{ item.adds }}</template>
                </span>
                <span class="h-ops">
                  <button class="h-btn" :disabled="rightReadOnly" @click="blockCopy(item.block ?? 0, 'r')">{{ t('diffUi.copyBlockRight') }}</button>
                  <button class="h-btn" :disabled="leftReadOnly" @click="blockCopy(item.block ?? 0, 'l')">{{ t('diffUi.copyBlockLeft') }}</button>
                </span>
              </div>
              <div v-else-if="item.kind === 'fold'" class="sbs-row fold-row">
                <span class="fold-pill" @click="expandFold(item.ri ?? 0)">
                  {{ t('diffUi.foldedSame', { count: item.hidden ?? 0 }) }}
                </span>
              </div>
              <div
                v-else
                class="sbs-row"
                :class="[
                  `op-${item.row?.op}`,
                  ignoreMinor && item.row?.op === 'minor' ? 'as-same' : '',
                  activeRi === item.ri ? 'active-row' : '',
                  flashRi === item.ri ? 'nav-hit' : ''
                ]"
                :data-ri="item.ri"
                @click="selectRow(item.ri ?? -1)"
              >
                <span class="c-no">{{ item.row?.left?.no ?? '' }}</span>
                <span
                  class="c-txt c-l"
                  :class="{ 'void-cell': !item.row?.left }"
                  :title="item.row?.left ? t('diffUi.dblClickToEdit') : ''"
                  @dblclick.stop="item.row && startInlineEdit(item.row, item.ri ?? 0, 'left')"
                  @contextmenu="item.row && openCtxMenu($event, item.row, item.ri ?? 0, 'left')"
                >
                  <input
                    v-if="editingCell && editingCell.ri === item.ri && editingCell.side === 'left'"
                    ref="editInputRef"
                    v-model="editingDraft"
                    class="inline-editor"
                    @keydown.enter.prevent="commitInlineEdit"
                    @keydown.esc.prevent="cancelInlineEdit"
                    @blur="commitInlineEdit"
                  />
                  <template v-else>
                    <span
                      v-for="(s, j) in item.row?.left?.segs"
                      :key="j"
                      :class="{
                        'seg-ch': s.changed && item.row?.op !== 'minor',
                        'seg-un': s.changed && item.row?.op === 'minor'
                      }"
                    >{{ s.text }}</span>
                  </template>
                </span>
                <!-- BC 中缝：差异行常驻显式箭头（→ / ←），无需悬停摸索 -->
                <span class="c-gap">
                  <span
                    v-if="item.row && canCopyTo(item.row, 'r')"
                    class="cp to-r"
                    :title="t('diffUi.copyToRight')"
                    @click.stop="rowCopy(item.ri ?? 0, 'r')"
                  >→</span>
                  <span
                    v-if="item.row && canCopyTo(item.row, 'l')"
                    class="cp to-l"
                    :title="t('diffUi.copyToLeft')"
                    @click.stop="rowCopy(item.ri ?? 0, 'l')"
                  >←</span>
                </span>
                <span class="c-no c-right">{{ item.row?.right?.no ?? '' }}</span>
                <span
                  class="c-txt c-r"
                  :class="{ 'void-cell': !item.row?.right }"
                  :title="item.row?.right ? t('diffUi.dblClickToEdit') : ''"
                  @dblclick.stop="item.row && startInlineEdit(item.row, item.ri ?? 0, 'right')"
                  @contextmenu="item.row && openCtxMenu($event, item.row, item.ri ?? 0, 'right')"
                >
                  <input
                    v-if="editingCell && editingCell.ri === item.ri && editingCell.side === 'right'"
                    ref="editInputRef"
                    v-model="editingDraft"
                    class="inline-editor"
                    @keydown.enter.prevent="commitInlineEdit"
                    @keydown.esc.prevent="cancelInlineEdit"
                    @blur="commitInlineEdit"
                  />
                  <template v-else>
                    <span
                      v-for="(s, j) in item.row?.right?.segs"
                      :key="j"
                      :class="{
                        'seg-ch': s.changed && item.row?.op !== 'minor',
                        'seg-un': s.changed && item.row?.op === 'minor'
                      }"
                    >{{ s.text }}</span>
                  </template>
                </span>
              </div>
            </template>
          </div>
        </div>
      </div>
    </div>

    <!-- 内联视图 -->
    <div v-if="result && inlineView" class="sbs-wrap">
      <div ref="inlineBox" class="sbs-box" @scroll.passive="onInlineScroll">
        <div v-if="inlineItems.length === 0" class="hint" style="padding: 12px">{{ t('diffUi.noDiffLines') }}</div>
        <div v-else class="v-spacer" :style="{ height: `${inlineTotalH}px` }">
          <div class="v-window" :style="{ transform: `translateY(${inlineOffsetY}px)` }">
            <div v-for="(it, i) in inlineVisible" :key="inlineStart + i" class="irow" :class="it.cls">
              <span class="c-no">{{ it.no }}</span>
              <span class="i-pm">{{ it.pm }}</span>
              <span class="c-txt">
                <span
                  v-for="(s, j) in it.segs"
                  :key="j"
                  :class="{ 'seg-ch': s.changed && !it.minor, 'seg-un': s.changed && it.minor }"
                >{{ s.text }}</span>
              </span>
            </div>
          </div>
        </div>
      </div>
    </div>

    <!-- 底部 Line Details（可折叠） -->
    <div v-if="result && lineDetails && !inlineView" class="line-details">
      <div class="ld-head" @click="showLineDetails = !showLineDetails">
        <span>{{ showLineDetails ? '▾' : '▸' }} {{ t('diffUi.lineDetails') }}</span>
        <span class="ld-hint">{{ t('diffUi.lineDetailsHint') }}</span>
      </div>
      <div v-if="showLineDetails" class="ld-body">
        <div class="ld-row">
          <span class="ld-tag ld-l">L{{ lineDetails.leftNo ?? '-' }}</span>
          <span class="ld-code">
            <span v-for="(s, j) in lineDetails.left" :key="j" :class="{ 'ld-ch': s.changed }">{{ s.text }}</span>
          </span>
        </div>
        <div class="ld-row">
          <span class="ld-tag ld-r">R{{ lineDetails.rightNo ?? '-' }}</span>
          <span class="ld-code">
            <span v-for="(s, j) in lineDetails.right" :key="j" :class="{ 'ld-ch': s.changed }">{{ s.text }}</span>
          </span>
        </div>
      </div>
    </div>

    <!-- BC 风格底部状态栏 -->
    <div v-if="result" class="stats-row bc-statusbar">
      <div class="sb-left">
        <el-tag v-if="liveBlocks.length === 0" type="success" size="small">{{ t('diffUi.synced') }}</el-tag>
        <template v-else>
          <span class="sb-diff">{{ t('diffUi.totalBlocks', { count: result.blocks }) }}</span>
          <span class="sb-sep">|</span>
          <span>{{ t('diffUi.deleted', { count: result.del }) }}</span>
          <span>{{ t('diffUi.added', { count: result.add }) }}</span>
          <span v-if="result.minor" class="sb-minor">{{ t('diffUi.minor', { count: result.minor }) }}</span>
          <span>{{ t('diffUi.same', { count: result.same }) }}</span>
          <span>{{ t('diffUi.remainingUnsynced', { count: liveBlocks.length }) }}</span>
        </template>
      </div>
      <div class="sb-right mono">
        <span v-if="activeRow">L:{{ activeRow.left?.no ?? '-' }} · R:{{ activeRow.right?.no ?? '-' }}</span>
        <span class="sb-sep">|</span>
        <span>{{ leftEnc.toUpperCase() }} {{ leftEol === '\r\n' ? 'CRLF' : 'LF' }}</span>
        <span class="sb-sep">/</span>
        <span>{{ rightEnc.toUpperCase() }} {{ rightEol === '\r\n' ? 'CRLF' : 'LF' }}</span>
        <span class="sb-sep">|</span>
        <span>{{ algo.toUpperCase() }}</span>
      </div>
    </div>

    <!-- 右键上下文菜单 -->
    <div
      v-if="ctxMenu"
      class="bc-ctxmenu"
      :style="{ left: `${ctxMenu.x}px`, top: `${ctxMenu.y}px` }"
      @click.stop
    >
      <div
        v-if="canCopyTo(ctxMenu.row, 'r')"
        class="ctx-item"
        @click="rowCopy(ctxMenu.ri, 'r'); closeCtxMenu()"
      >→ {{ t('diffUi.copyToRight') }}</div>
      <div
        v-if="canCopyTo(ctxMenu.row, 'l')"
        class="ctx-item"
        @click="rowCopy(ctxMenu.ri, 'l'); closeCtxMenu()"
      >← {{ t('diffUi.copyToLeft') }}</div>
      <div
        v-if="(ctxMenu.side === 'left' && ctxMenu.row.left && !leftReadOnly) || (ctxMenu.side === 'right' && ctxMenu.row.right && !rightReadOnly)"
        class="ctx-item"
        @click="startInlineEdit(ctxMenu.row, ctxMenu.ri, ctxMenu.side); closeCtxMenu()"
      >{{ t('diffUi.ctxEditLine') }}</div>
      <div
        v-if="(pendingAlignLeft === null && ctxMenu.row.left) || (pendingAlignLeft !== null && ctxMenu.row.right)"
        class="ctx-item"
        @click="onAlignAction(ctxMenu.row); closeCtxMenu()"
      >⇔ {{ pendingAlignLeft === null ? t('diffUi.alignStartLeft') : t('diffUi.alignPairRight', { line: pendingAlignLeft }) }}</div>
      <div class="ctx-item" @click="copyCellText(ctxMenu.row, ctxMenu.side)">{{ t('diffUi.ctxCopyText') }}</div>
      <div v-if="anchors.length" class="ctx-item ctx-danger" @click="clearAnchors(); closeCtxMenu()">
        {{ t('diffUi.alignClearAll') }}
      </div>
    </div>
  </div>
</template>

<style scoped>
.bc-text-root {
  --bc-map-w: 16px;
  --bc-no-w: 48px;
  --bc-gap-w: 38px;
  --bc-sb-thumb: rgba(148, 163, 184, 0.35);
  --bc-sb-track: transparent;
  display: flex;
  flex-direction: column;
  block-size: 100%;
  min-block-size: 0;
  overflow: clip;
  background: var(--el-bg-color-page);
}
.bc-toolbar {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
  padding-block: 7px;
  padding-inline: 12px;
  background: var(--el-bg-color-overlay);
  border-block-end: 1px solid var(--el-border-color-lighter);
  flex-shrink: 0;
}
.tb-group {
  display: inline-flex;
  align-items: center;
  gap: 6px;
}
.tb-sep {
  inline-size: 1px;
  block-size: 16px;
  background: var(--el-border-color-lighter);
  flex-shrink: 0;
}
.bc-toggle-btn {
  display: inline-flex;
  align-items: center;
  gap: 3px;
  block-size: 24px;
  padding-inline: 9px;
  border: 1px solid var(--el-border-color);
  border-radius: 5px;
  background: transparent;
  color: var(--el-text-color-secondary);
  font-size: 11.5px;
  font-weight: 500;
  cursor: pointer;
  transition: all 0.14s ease;
}
.bc-toggle-btn:hover {
  border-color: var(--el-color-primary);
  color: var(--el-text-color-primary);
}
.bc-toggle-btn.active {
  background: rgba(56, 189, 248, 0.16);
  border-color: rgba(56, 189, 248, 0.55);
  color: #38bdf8;
}
.nav-pill {
  display: inline-flex;
  align-items: center;
  gap: 2px;
  block-size: 24px;
  padding-inline: 3px;
  border-radius: 6px;
  background: var(--el-fill-color-darker);
  border: 1px solid var(--el-border-color-lighter);
}
.nav-pill-btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  inline-size: 20px;
  block-size: 18px;
  padding: 0;
  border: none;
  border-radius: 4px;
  background: transparent;
  color: var(--el-text-color-secondary);
  cursor: pointer;
}
.nav-pill-btn:hover:not(:disabled) {
  background: var(--el-fill-color-dark);
  color: var(--el-text-color-primary);
}
.nav-pill-btn:disabled {
  opacity: 0.35;
  cursor: not-allowed;
}
.diff-summary-pills {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  font-size: 11px;
  font-weight: 600;
}
.sum-pill {
  padding: 1px 6px;
  border-radius: 999px;
  line-height: 1.4;
}
.sum-pill.is-del {
  color: #f87171;
  background: rgba(248, 113, 113, 0.14);
}
.sum-pill.is-add {
  color: #4ade80;
  background: rgba(74, 222, 128, 0.14);
}
.inline-chk {
  margin-inline: 2px;
}
.tb-right {
  margin-inline-start: auto;
  display: inline-flex;
  align-items: center;
  gap: 4px;
}
.find-bar {
  display: flex;
  align-items: safe center;
  gap: 6px;
  padding-block: 4px;
  padding-inline: 8px;
  background: var(--el-bg-color-overlay);
  border-block-end: 1px solid var(--el-border-color-lighter);
  flex-shrink: 0;
}
.find-input {
  inline-size: 240px;
  block-size: 24px;
  padding-inline: 8px;
  border: 1px solid var(--el-border-color);
  border-radius: 4px;
  background: var(--el-bg-color);
  color: var(--el-text-color-primary);
  font-size: 12px;
  outline: none;
}
.find-stat {
  font-size: 12px;
  color: var(--el-text-color-secondary);
}
.rules-pop {
  display: flex;
  flex-direction: column;
  gap: 6px;
}
.rules-label {
  font-size: 12px;
  color: var(--el-text-color-secondary);
  margin-block-start: 2px;
}
.rules-anchors {
  display: flex;
  align-items: center;
  justify-content: space-between;
  font-size: 12px;
  color: var(--el-color-warning);
}
/* 与下方缩略条/左栏/中缝/右栏共享同一垂直结构线，无缝衔接 */
.bc-pane-headers {
  display: grid;
  grid-template-columns: var(--bc-map-w) minmax(0, 1fr) var(--bc-gap-w) minmax(0, 1fr);
  align-items: stretch;
  block-size: 36px;
  background: var(--el-fill-color-darker);
  border-block-end: 1px solid var(--el-border-color-lighter);
  overflow-y: auto;
  scrollbar-gutter: stable;
  scrollbar-width: thin;
  scrollbar-color: var(--bc-sb-thumb) var(--bc-sb-track);
  flex-shrink: 0;
}
.hdr-map-cap {
  background: var(--el-fill-color-darker);
  border-inline-end: 1px solid var(--el-border-color-lighter);
  box-sizing: border-box;
}
.hdr-gap-cap {
  display: flex;
  align-items: center;
  justify-content: center;
  background: var(--el-fill-color-darker);
  border-inline: 1px solid var(--el-border-color-lighter);
  box-sizing: border-box;
}
.pane-hdr {
  display: flex;
  align-items: center;
  gap: 6px;
  min-inline-size: 0;
  padding-inline: 8px 6px;
  transition: background-color 0.15s ease;
}
.pane-hdr:focus-within {
  background: var(--el-bg-color-overlay);
}
.pane-hdr.drop-over {
  background: var(--el-color-primary-light-9);
  box-shadow: inset 0 0 0 1px var(--el-color-primary);
}
.pane-badge {
  flex: 0 0 20px;
  block-size: 20px;
  line-height: 20px;
  text-align: center;
  border-radius: 5px;
  font-family: var(--font-mono);
  font-size: 10px;
  font-weight: 700;
  color: var(--el-text-color-secondary);
  background: var(--el-fill-color);
  user-select: none;
}
.pane-badge.is-left {
  color: #f87171;
  background: rgba(248, 113, 113, 0.14);
}
.pane-badge.is-right {
  color: #4ade80;
  background: rgba(74, 222, 128, 0.14);
}
.path-input {
  flex: 1 1 0;
  min-inline-size: 0;
  font-family: var(--font-mono);
  font-size: 12px;
}
.path-input :deep(.el-input__wrapper) {
  background: transparent;
  box-shadow: none !important;
  padding-inline: 4px;
}
.path-input :deep(.el-input__inner) {
  height: 24px;
  line-height: 24px;
  font-size: 12px;
}
.hdr-acts {
  display: inline-flex;
  align-items: center;
  gap: 1px;
  flex-shrink: 0;
}
.hdr-ico-btn,
.swap-btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  inline-size: 22px;
  block-size: 22px;
  padding: 0;
  border: none;
  border-radius: 4px;
  background: transparent;
  color: var(--el-text-color-secondary);
  cursor: pointer;
  font-size: 13px;
}
.hdr-ico-btn:hover,
.swap-btn:hover {
  background: var(--el-fill-color-dark);
  color: var(--el-text-color-primary);
}
.hdr-ico-btn.locked {
  color: var(--el-color-warning);
  background: rgba(230, 162, 60, 0.14);
}
.mono {
  font-family: var(--font-mono);
}
.editors {
  display: grid;
  grid-template-columns: minmax(0, 1fr) minmax(0, 1fr);
  column-gap: 12px;
  padding: 10px 12px;
  background: var(--el-bg-color-page);
  border-block-end: 1px solid var(--el-border-color-lighter);
  flex-shrink: 0;
}
.editors.is-full {
  flex: 1 1 0;
  min-block-size: 0;
  border-block-end: none;
}
.editor-card {
  display: flex;
  flex-direction: column;
  min-block-size: 0;
  border-radius: 8px;
  overflow: hidden;
  border: 1px solid var(--el-border-color-lighter);
  background: var(--el-bg-color-overlay);
  transition: border-color 0.15s ease;
}
.editor-card:focus-within {
  border-color: var(--el-color-primary);
}
.editor-card.drop-over {
  border-color: var(--el-color-primary);
  box-shadow: inset 0 0 0 1px var(--el-color-primary);
}
.editor-textarea {
  flex: 1;
  display: flex;
  min-block-size: 0;
}
.editor-textarea :deep(.el-textarea__inner) {
  height: 100% !important;
  border: none !important;
  box-shadow: none !important;
  border-radius: 0 !important;
  background: transparent !important;
  padding: 10px 12px;
  font-size: 12.5px;
  line-height: 1.6;
}
.pad-h {
  padding-block: 2px;
  padding-inline: 8px;
}
.hint {
  font-size: 12px;
  color: var(--el-text-color-secondary);
}
.warn {
  color: var(--el-color-warning);
}
.align-banner {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding-block: 3px;
  padding-inline: 10px;
  font-size: 12px;
  background: rgba(230, 162, 60, 0.16);
  color: var(--el-color-warning);
  flex-shrink: 0;
}
.nav-count {
  font-size: 11px;
  color: var(--el-text-color-regular);
  padding-inline: 5px;
  text-align: center;
  min-inline-size: 42px;
}

/* ===== BC 主体对比区（最左侧缩略条 + 满高对称双栏） ===== */
.sbs-wrap {
  flex: 1 1 0;
  min-block-size: 160px;
  display: flex;
  overflow: clip;
  position: relative;
}
.sbs-map {
  position: relative;
  flex: 0 0 var(--bc-map-w);
  border-inline-end: 1px solid var(--el-border-color-lighter);
  background: var(--el-fill-color-darker);
  user-select: none;
  box-sizing: border-box;
}
.map-mark {
  position: absolute;
  inset-inline: 3px;
  min-block-size: 2px;
  border-radius: 1px;
  cursor: pointer;
  opacity: 0.85;
}
.map-mark:hover {
  opacity: 1;
}
.mk-del {
  background: #e5534b;
}
.mk-add {
  background: #57ab5a;
}
.mk-mixed {
  background: #e5534b;
}
.mk-minor {
  background: #58a6ff;
}
.map-vp {
  position: absolute;
  inset-inline: 0;
  background: rgba(255, 255, 255, 0.08);
  border-block: 1px solid rgba(255, 255, 255, 0.35);
  pointer-events: none;
}
.sbs-box {
  flex: 1 1 0;
  min-inline-size: 0;
  overflow-y: auto;
  overflow-x: hidden;
  scrollbar-gutter: stable;
  overscroll-behavior: contain;
  scrollbar-width: thin;
  scrollbar-color: var(--bc-sb-thumb) var(--bc-sb-track);
  background: var(--el-bg-color-page);
  font-family: var(--font-mono);
  font-size: 12.5px;
  line-height: 24px;
  color: var(--el-text-color-regular);
}
@supports not (scrollbar-color: auto) {
  .sbs-box,
  .bc-pane-headers {
    scrollbar-width: auto;
  }
  .sbs-box::-webkit-scrollbar {
    inline-size: 8px;
    block-size: 8px;
  }
  .sbs-box::-webkit-scrollbar-thumb {
    background: var(--bc-sb-thumb);
    border-radius: 4px;
  }
  .sbs-box::-webkit-scrollbar-track {
    background: var(--bc-sb-track);
  }
}
.v-spacer {
  position: relative;
  inline-size: 100%;
}
.v-window {
  position: absolute;
  inset-block-start: 0;
  inset-inline: 0;
  will-change: transform;
}
.sbs-row {
  display: grid;
  grid-template-columns: var(--bc-no-w) minmax(0, 1fr) var(--bc-gap-w) var(--bc-no-w) minmax(0, 1fr);
  align-items: center;
  block-size: 24px;
  box-sizing: border-box;
}
.active-row {
  box-shadow: inset 0 0 0 1px rgba(59, 130, 246, 0.45);
}
.c-no {
  color: var(--el-text-color-placeholder);
  text-align: end;
  padding-inline: 7px;
  user-select: none;
  font-size: 11px;
  background: var(--el-fill-color-darker);
  border-inline-end: 1px solid var(--el-border-color-lighter);
  block-size: 24px;
  box-sizing: border-box;
}
.c-no.c-right {
  border-inline-start: none;
}
.c-txt {
  padding-inline: 8px;
  white-space: pre;
  overflow: hidden;
  text-overflow: ellipsis;
  block-size: 24px;
  min-inline-size: 0;
}
/* BC 缺侧斜线灰底空洞 */
.void-cell {
  background: repeating-linear-gradient(
    -45deg,
    rgba(128, 128, 128, 0.06),
    rgba(128, 128, 128, 0.06) 4px,
    transparent 4px,
    transparent 8px
  );
}
.inline-editor {
  inline-size: 100%;
  block-size: 20px;
  line-height: 20px;
  padding-inline: 4px;
  border: 1px solid var(--el-color-primary);
  background: var(--el-bg-color);
  color: var(--el-text-color-primary);
  font-family: var(--font-mono);
  font-size: 12px;
  outline: none;
  box-sizing: border-box;
}

/* 现代 IDE 语义配色：左删/改=柔红，右增/改=柔绿，次要差异=柔蓝 */
.op-changed .c-l {
  background: rgba(248, 81, 73, 0.13);
  box-shadow: inset 2px 0 0 rgba(248, 81, 73, 0.72);
}
.op-changed .c-r {
  background: rgba(63, 185, 80, 0.13);
  box-shadow: inset 2px 0 0 rgba(63, 185, 80, 0.72);
}
.op-changed .c-l .seg-ch {
  background: rgba(248, 81, 73, 0.34);
  border-radius: 3px;
}
.op-changed .c-r .seg-ch {
  background: rgba(63, 185, 80, 0.32);
  border-radius: 3px;
}
.op-only-left .c-l {
  background: rgba(248, 81, 73, 0.15);
  box-shadow: inset 2px 0 0 rgba(248, 81, 73, 0.8);
}
.op-only-right .c-r {
  background: rgba(63, 185, 80, 0.15);
  box-shadow: inset 2px 0 0 rgba(63, 185, 80, 0.8);
}
.op-minor .c-l,
.op-minor .c-r {
  background: rgba(56, 189, 248, 0.1);
}
.op-minor .seg-un {
  background: rgba(56, 189, 248, 0.28);
  border-radius: 3px;
}
.op-minor.as-same .c-l,
.op-minor.as-same .c-r,
.op-minor.as-same .seg-un {
  background: transparent;
}

/* 中缝：简洁对称边框 + 柔和复制箭头 */
.c-gap {
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 2px;
  block-size: 24px;
  background: var(--el-fill-color-darker);
  border-inline: 1px solid var(--el-border-color-lighter);
  box-sizing: border-box;
}
.cp {
  inline-size: 16px;
  block-size: 16px;
  line-height: 15px;
  text-align: center;
  border-radius: 4px;
  font-size: 11px;
  font-weight: 700;
  cursor: pointer;
  user-select: none;
  color: #f59e0b;
  background: rgba(245, 158, 11, 0.14);
  transition: background-color 0.12s ease, color 0.12s ease;
}
.cp:hover {
  background: #f59e0b;
  color: #111827;
}

.head-row {
  background: var(--el-fill-color-darker);
  border-block: 1px solid var(--el-border-color-lighter);
  font-family: var(--el-font-family, sans-serif);
  font-size: 11px;
  color: var(--el-text-color-secondary);
  user-select: none;
}
.h-title {
  grid-column: 1 / 3;
  padding-inline-start: 8px;
  color: var(--el-color-primary);
}
.h-ops {
  grid-column: 4 / 6;
  display: flex;
  gap: 6px;
  padding-inline-start: 8px;
}
.h-btn {
  background: none;
  border: 1px solid var(--el-border-color);
  color: var(--el-text-color-secondary);
  font-size: 11px;
  border-radius: 3px;
  padding: 0 6px;
  height: 18px;
  cursor: pointer;
}
.h-btn:hover:not(:disabled) {
  border-color: var(--el-color-primary);
  color: var(--el-color-primary);
}
.fold-row {
  display: flex;
  align-items: center;
  justify-content: center;
  background: var(--el-fill-color-extra-light);
}
.fold-pill {
  padding: 0 12px;
  height: 18px;
  line-height: 18px;
  font-size: 11px;
  color: var(--el-text-color-secondary);
  background: var(--el-fill-color-light);
  border: 1px solid var(--el-border-color-lighter);
  border-radius: 10px;
  cursor: pointer;
}
.fold-pill:hover {
  color: var(--el-color-primary);
  border-color: var(--el-color-primary);
}
@keyframes navflash {
  0% {
    box-shadow: inset 0 0 0 2px var(--el-color-primary);
  }
  100% {
    box-shadow: inset 0 0 0 0 transparent;
  }
}
.nav-hit {
  animation: navflash 0.9s ease;
}

/* Line Details 底栏 */
.line-details {
  border-top: 1px solid var(--el-border-color-lighter);
  background: var(--el-bg-color);
  flex-shrink: 0;
}
.ld-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 2px 8px;
  font-size: 11px;
  color: var(--el-text-color-secondary);
  background: var(--el-fill-color-lighter);
  cursor: pointer;
  user-select: none;
}
.ld-body {
  overflow-x: auto;
  font-family: var(--font-mono);
  font-size: 12px;
  line-height: 20px;
}
.ld-row {
  display: flex;
  align-items: center;
  min-height: 20px;
  white-space: pre;
}
.ld-row + .ld-row {
  border-top: 1px solid var(--el-border-color-extra-light);
}
.ld-tag {
  flex: 0 0 54px;
  padding: 0 6px;
  text-align: right;
  font-size: 11px;
  color: var(--el-text-color-placeholder);
  border-right: 1px solid var(--el-border-color-lighter);
  user-select: none;
}
.ld-code {
  padding: 0 8px;
}
.ld-ch {
  background: rgba(229, 83, 75, 0.36);
  border-radius: 2px;
}

/* BC 底部状态栏 */
.bc-statusbar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  padding: 3px 10px;
  font-size: 11px;
  color: var(--el-text-color-secondary);
  background: var(--el-fill-color-darker);
  border-top: 1px solid var(--el-border-color-lighter);
  flex-shrink: 0;
}
.sb-left,
.sb-right {
  display: flex;
  align-items: center;
  gap: 8px;
}
.sb-diff {
  color: #e5534b;
  font-weight: 600;
}
.sb-minor {
  color: #58a6ff;
}
.sb-sep {
  opacity: 0.4;
}

/* 右键菜单 */
.bc-ctxmenu {
  position: fixed;
  z-index: 2000;
  min-width: 160px;
  padding: 4px 0;
  background: var(--el-bg-color-overlay);
  border: 1px solid var(--el-border-color);
  border-radius: 6px;
  box-shadow: 0 6px 18px rgba(0, 0, 0, 0.35);
  font-size: 12px;
}
.ctx-item {
  padding: 5px 12px;
  cursor: pointer;
  color: var(--el-text-color-regular);
}
.ctx-item:hover {
  background: var(--el-color-primary-light-9);
  color: var(--el-color-primary);
}
.ctx-danger {
  color: var(--el-color-danger);
}

/* 内联视图 */
.irow {
  display: grid;
  grid-template-columns: 48px 20px minmax(0, 1fr);
  align-items: center;
  height: 24px;
}
.i-pm {
  text-align: center;
  color: var(--el-text-color-secondary);
  user-select: none;
}
.il-del .c-txt {
  background: rgba(229, 83, 75, 0.14);
}
.il-add .c-txt {
  background: rgba(87, 171, 90, 0.14);
}
.irow .seg-ch {
  background: rgba(229, 83, 75, 0.36);
  border-radius: 2px;
}
.irow .seg-un {
  background: rgba(88, 166, 255, 0.3);
  border-radius: 2px;
}
</style>

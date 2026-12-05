<script setup lang="ts">
/**
 * 超大日志分析器（对标 Klogg / glogg）：
 * - 磁盘稀疏索引 + 两级缓冲虚拟滚动（IPC 预取缓存 + DOM 滞回切片 + 原子位移锁定 + 百万行比例映射）
 * - 上下分屏：上方全量日志 + 下方过滤命中区（支持布尔 AND/OR/NOT 与正则，点击命中行预取上下文后秒跳并聚焦主窗格）
 * - 键盘上下/翻页/Home/End 平滑浏览上下文；多规则关键词彩色高亮（预分配样式引用，零每帧重分配）
 * - 嵌入式耗时分析：点击行设基准 A，Shift+点击另一行自动计算精确时间差 Δt
 * - 支持一键打开 DevKit 串口/SSH 历史日志，以及 tail -f 实时追踪追加
 */
import { computed, nextTick, onBeforeUnmount, onMounted, ref, shallowRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { usePanelMessage } from '@renderer/composables/panelOverlays'
import { Download, FolderOpened, MagicStick, Refresh, Search, Timer } from '@element-plus/icons-vue'
import type { DiffEncoding } from '../../../shared/diff'
import {
  computeVirtualMetrics,
  computeWindowOffsetY,
  DEFAULT_HIGHLIGHT_RULES,
  extractTimestampMs,
  formatDurationMs,
  isBufferCovering,
  scrollTopToVirtualTop,
  virtualTopToScrollTop,
  type HighlightRule,
  type LogLineItem,
  type LogOpenRes,
  type LogRecentItem
} from '../../../shared/logviewer'
import { ENCODINGS } from '../composables/useDiff'

const props = defineProps<{ panelId: string }>()
const ElMessage = usePanelMessage()
const { t } = useI18n()

function call<T>(action: string, payload: unknown = {}): Promise<T> {
  return window.api.invoke('logviewer', action, props.panelId, payload) as Promise<T>
}

// ---------- 虚拟滚动常量 ----------
const ROW_H = 22
/** DOM 层上下超扫行数与滞回边界（小幅滚轮/上下键不触发 Vue 重渲染） */
const DOM_OVERSCAN = 28
const DOM_MARGIN = 10
/** IPC 预取缓存上下超扫行数与后台预取阈值（跳转后 ±75 行浏览零 IPC） */
const FETCH_OVERSCAN = 120
const FETCH_MARGIN = 45
const EMPTY_STYLE: Record<string, string> = {}

// ---------- 文件状态 ----------
const filePath = ref('')
const enc = ref<DiffEncoding>('auto')
const fileSize = ref(0)
const totalLines = ref(0)
const busy = ref(false)
const tailLive = ref(false)
const recentLogs = ref<LogRecentItem[]>([])
const dropOver = ref(false)

// ---------- 高亮规则（预分配稳定样式对象，避免每帧分配新对象） ----------
const rules = ref<HighlightRule[]>(DEFAULT_HIGHLIGHT_RULES.map((r) => ({ ...r })))
const newRulePattern = ref('')
const newRuleColor = ref('#d2a8ff')

function addRule(): void {
  const p = newRulePattern.value.trim()
  if (!p) return
  rules.value.push({
    id: `custom-${Date.now()}`,
    pattern: p,
    color: newRuleColor.value,
    bg: `${newRuleColor.value}22`,
    enabled: true,
    isRegex: false
  })
  newRulePattern.value = ''
}

function removeRule(id: string): void {
  rules.value = rules.value.filter((r) => r.id !== id)
}

const compiledRules = computed(() => {
  const out: Array<{ test: (line: string) => boolean; style: Record<string, string> }> = []
  for (const r of rules.value) {
    if (!r.enabled || !r.pattern.trim()) continue
    const style: Record<string, string> = { color: r.color, backgroundColor: r.bg }
    if (r.isRegex) {
      try {
        const re = new RegExp(r.pattern, 'i')
        out.push({ test: (line) => re.test(line), style })
      } catch {
        /* 忽略非法正则 */
      }
    } else {
      const needle = r.pattern.toLowerCase()
      out.push({ test: (line) => line.toLowerCase().includes(needle), style })
    }
  }
  return out
})

function rowStyle(text: string): Record<string, string> {
  for (const r of compiledRules.value) {
    if (r.test(text)) return r.style
  }
  return EMPTY_STYLE
}

/** 估算宽行最小像素宽度（单调递增，避免纵向滚动时横向滚动条收缩拉回 scrollLeft） */
function growMinWidth(lines: LogLineItem[], target: { value: number }): void {
  let maxLen = 0
  for (const it of lines) {
    if (it.text.length > maxLen) maxLen = it.text.length
  }
  if (maxLen > 80) {
    const est = Math.min(24_000, Math.ceil(maxLen * 7.6) + 96)
    if (est > target.value) target.value = est
  }
}

// ---------- 上窗格：全量日志两级缓冲虚拟滚动 ----------
const mainBox = ref<HTMLElement | null>(null)
const mainViewportH = ref(360)
const mainLines = shallowRef<LogLineItem[]>([])
const mainRenderedFirstIdx = ref(0)
const mainScaledScrollTop = ref(0)
const mainScaledVirtualTop = ref(0)
const mainMinWidthPx = ref(0)
const activeLine = ref<number>(-1)
const flashLine = ref<number>(-1)
const gotoInput = ref('')

const mainMetrics = computed(() => computeVirtualMetrics(totalLines.value, ROW_H, mainViewportH.value))
const mainOffsetY = computed(() =>
  computeWindowOffsetY(
    mainRenderedFirstIdx.value,
    ROW_H,
    mainScaledScrollTop.value,
    mainScaledVirtualTop.value,
    mainMetrics.value.isScaled
  )
)

// 非响应式高频状态：非缩放模式下小幅滚动零 Vue 响应式触发
let curMainScrollTop = 0
let curMainVirtualTop = 0
let expectedMainScrollTop: number | null = null
let mainDomStart = 0
let mainDomEnd = -1
let mainCache: { startIdx: number; lines: LogLineItem[] } = { startIdx: 0, lines: [] }
let mainGen = 0
let mainFetching = false
let mainFetchPending = false
let jumpSeq = 0
let flashTimer: ReturnType<typeof setTimeout> | null = null

function getMainVisibleRange(): { visStart: number; visEnd: number } {
  const total = totalLines.value
  if (total <= 0) return { visStart: 0, visEnd: -1 }
  const visStart = Math.max(0, Math.floor(curMainVirtualTop / ROW_H))
  const visEnd = Math.min(total - 1, Math.ceil((curMainVirtualTop + mainViewportH.value) / ROW_H))
  return { visStart, visEnd }
}

/** 仅当视口进入 DOM 滞回边界外（或强制刷新）时才从内存缓存切片并原子更新偏移 */
function syncMainDomSlice(force = false): void {
  const total = totalLines.value
  if (total <= 0) {
    if (mainLines.value.length > 0) {
      mainDomStart = 0
      mainDomEnd = -1
      mainRenderedFirstIdx.value = 0
      mainLines.value = []
    }
    return
  }
  const { visStart, visEnd } = getMainVisibleRange()
  if (!force && mainLines.value.length > 0 && isBufferCovering(mainDomStart, mainDomEnd, visStart, visEnd, total, DOM_MARGIN)) {
    return
  }
  const wantStart = Math.max(0, visStart - DOM_OVERSCAN)
  const wantEnd = Math.min(total - 1, visEnd + DOM_OVERSCAN)
  const cacheEnd = mainCache.startIdx + mainCache.lines.length - 1
  const sliceStart = Math.max(wantStart, mainCache.startIdx)
  const sliceEnd = Math.min(wantEnd, cacheEnd)
  if (sliceStart <= sliceEnd && mainCache.lines.length > 0) {
    const relStart = sliceStart - mainCache.startIdx
    const relEnd = sliceEnd - mainCache.startIdx + 1
    mainDomStart = sliceStart
    mainDomEnd = sliceEnd
    mainRenderedFirstIdx.value = sliceStart
    mainLines.value = mainCache.lines.slice(relStart, relEnd)
  } else {
    mainDomStart = 0
    mainDomEnd = -1
    mainRenderedFirstIdx.value = 0
    mainLines.value = []
  }
}

async function fetchMainBufferFor(visStart: number, visEnd: number, gen: number): Promise<boolean> {
  const total = totalLines.value
  if (total <= 0) return false
  const fetchStart = Math.max(0, visStart - FETCH_OVERSCAN)
  const fetchEnd = Math.min(total - 1, visEnd + FETCH_OVERSCAN)
  const count = fetchEnd - fetchStart + 1
  if (count <= 0) return false
  const res = await call<{ ok: boolean; lines: LogLineItem[] }>('slice', {
    startLine: fetchStart + 1,
    count
  })
  if (gen !== mainGen || !res.ok) return false
  mainCache = { startIdx: fetchStart, lines: res.lines }
  growMinWidth(res.lines, mainMinWidthPx)
  return true
}

/** 单飞 + 合并预取：连续高速滚动绝不丢弃在途 IPC，完成后立即按最新位置补齐 */
function ensureMainCache(force = false): void {
  const total = totalLines.value
  if (total <= 0) return
  const { visStart, visEnd } = getMainVisibleRange()
  const cacheEnd = mainCache.startIdx + mainCache.lines.length - 1
  if (!force && isBufferCovering(mainCache.startIdx, cacheEnd, visStart, visEnd, total, FETCH_MARGIN)) {
    return
  }
  if (mainFetching) {
    mainFetchPending = true
    return
  }
  const gen = mainGen
  mainFetching = true
  mainFetchPending = false
  void fetchMainBufferFor(visStart, visEnd, gen).then((ok) => {
    if (gen !== mainGen) return
    mainFetching = false
    if (ok) syncMainDomSlice(true)
    if (mainFetchPending) {
      mainFetchPending = false
      ensureMainCache()
    }
  })
}

function applyMainVirtualTop(vTop: number, forceDomSlice = false): void {
  const box = mainBox.value
  if (!box) return
  const m = mainMetrics.value
  const clampedV = Math.max(0, Math.min(vTop, m.maxVirtualTop))
  curMainVirtualTop = clampedV
  const targetScrollTop = virtualTopToScrollTop(clampedV, m)
  if (Math.abs(box.scrollTop - targetScrollTop) >= 0.5) {
    box.scrollTop = targetScrollTop
    expectedMainScrollTop = box.scrollTop
  }
  curMainScrollTop = box.scrollTop
  if (m.isScaled) {
    mainScaledScrollTop.value = curMainScrollTop
    mainScaledVirtualTop.value = curMainVirtualTop
  }
  syncMainDomSlice(forceDomSlice)
  ensureMainCache()
}

function onMainScroll(): void {
  const box = mainBox.value
  if (!box) return
  const st = box.scrollTop
  if (expectedMainScrollTop !== null && Math.abs(st - expectedMainScrollTop) <= 1.5) {
    expectedMainScrollTop = null
    return
  }
  expectedMainScrollTop = null
  if (box.clientHeight > 0 && box.clientHeight !== mainViewportH.value) {
    mainViewportH.value = box.clientHeight
  }
  const m = mainMetrics.value
  curMainScrollTop = st
  curMainVirtualTop = scrollTopToVirtualTop(st, m)
  if (m.isScaled) {
    mainScaledScrollTop.value = curMainScrollTop
    mainScaledVirtualTop.value = curMainVirtualTop
  }
  syncMainDomSlice()
  ensureMainCache()
}

/** 仅在百万行缩放模式下挂载非 passive 滚轮监听，保证 1:1 自然滚速且不影响普通文件 GPU 合成线程滚动 */
function onMainScaledWheel(e: WheelEvent): void {
  const m = mainMetrics.value
  if (!m.isScaled) return
  if (e.ctrlKey || e.metaKey || Math.abs(e.deltaY) < Math.abs(e.deltaX)) return
  e.preventDefault()
  let dy = e.deltaY
  if (e.deltaMode === 1) dy *= ROW_H
  else if (e.deltaMode === 2) dy *= mainViewportH.value
  applyMainVirtualTop(curMainVirtualTop + dy)
}

let scaledWheelAttached = false
function syncScaledWheelListener(): void {
  const box = mainBox.value
  const need = Boolean(box && mainMetrics.value.isScaled)
  if (need && !scaledWheelAttached && box) {
    box.addEventListener('wheel', onMainScaledWheel, { passive: false })
    scaledWheelAttached = true
  } else if (!need && scaledWheelAttached && box) {
    box.removeEventListener('wheel', onMainScaledWheel)
    scaledWheelAttached = false
  }
}

watch(
  () => mainMetrics.value.isScaled,
  () => syncScaledWheelListener()
)

async function jumpToLine(lineNo: number, focusMain = true): Promise<void> {
  const box = mainBox.value
  if (!box || totalLines.value === 0) return
  if (box.clientHeight > 0) mainViewportH.value = box.clientHeight

  const clamped = Math.max(1, Math.min(lineNo, totalLines.value))
  const m = mainMetrics.value
  const targetVTop = Math.max(
    0,
    Math.min((clamped - 1) * ROW_H - Math.floor(mainViewportH.value / 2) + Math.floor(ROW_H / 2), m.maxVirtualTop)
  )
  const visStart = Math.max(0, Math.floor(targetVTop / ROW_H))
  const visEnd = Math.min(totalLines.value - 1, Math.ceil((targetVTop + mainViewportH.value) / ROW_H))
  const cacheEnd = mainCache.startIdx + mainCache.lines.length - 1
  const gen = mainGen
  const myJump = ++jumpSeq

  // 先预取目标行 ±120 行上下文再原子定位，彻底消除跳转瞬间的白屏/跳动与重复取数
  if (!isBufferCovering(mainCache.startIdx, cacheEnd, visStart, visEnd, totalLines.value, FETCH_MARGIN)) {
    const ok = await fetchMainBufferFor(visStart, visEnd, gen)
    if (!ok || myJump !== jumpSeq || gen !== mainGen) return
  }

  activeLine.value = clamped
  flashLine.value = clamped
  if (flashTimer) clearTimeout(flashTimer)
  flashTimer = setTimeout(() => {
    if (flashLine.value === clamped) flashLine.value = -1
    flashTimer = null
  }, 900)

  applyMainVirtualTop(targetVTop, true)
  if (focusMain) {
    mainBox.value?.focus({ preventScroll: true })
  }
}

function onMainKeydown(e: KeyboardEvent): void {
  if (totalLines.value === 0) return
  const visibleRows = Math.max(1, Math.floor(mainViewportH.value / ROW_H))
  const visFirst = Math.floor(curMainVirtualTop / ROW_H) + 1
  const visLast = Math.min(totalLines.value, Math.floor((curMainVirtualTop + mainViewportH.value - 1) / ROW_H) + 1)
  const activeVisible = activeLine.value >= visFirst && activeLine.value <= visLast

  if (e.key === 'ArrowDown') {
    e.preventDefault()
    if (activeVisible) {
      const next = Math.min(totalLines.value, activeLine.value + 1)
      activeLine.value = next
      const lookaheadBottom = (next + 1) * ROW_H
      if (lookaheadBottom > curMainVirtualTop + mainViewportH.value) {
        applyMainVirtualTop(lookaheadBottom - mainViewportH.value)
      }
    } else {
      applyMainVirtualTop(curMainVirtualTop + ROW_H * 3)
    }
  } else if (e.key === 'ArrowUp') {
    e.preventDefault()
    if (activeVisible) {
      const next = Math.max(1, activeLine.value - 1)
      activeLine.value = next
      const lookaheadTop = Math.max(0, (next - 2) * ROW_H)
      if (lookaheadTop < curMainVirtualTop) {
        applyMainVirtualTop(lookaheadTop)
      }
    } else {
      applyMainVirtualTop(curMainVirtualTop - ROW_H * 3)
    }
  } else if (e.key === 'PageDown') {
    e.preventDefault()
    const step = Math.max(1, visibleRows - 2)
    if (activeVisible) activeLine.value = Math.min(totalLines.value, activeLine.value + step)
    applyMainVirtualTop(curMainVirtualTop + step * ROW_H)
  } else if (e.key === 'PageUp') {
    e.preventDefault()
    const step = Math.max(1, visibleRows - 2)
    if (activeVisible) activeLine.value = Math.max(1, activeLine.value - step)
    applyMainVirtualTop(curMainVirtualTop - step * ROW_H)
  } else if (e.key === 'Home') {
    e.preventDefault()
    void jumpToLine(1, false)
  } else if (e.key === 'End') {
    e.preventDefault()
    void jumpToLine(totalLines.value, false)
  }
}

function onGotoEnter(): void {
  const n = parseInt(gotoInput.value.trim(), 10)
  if (!Number.isNaN(n) && n >= 1) void jumpToLine(n)
}

// ---------- 嵌入式时间戳耗时差（Δt） ----------
const pinA = ref<{ lineNo: number; ts: number } | null>(null)
const pinB = ref<{ lineNo: number; ts: number } | null>(null)

const deltaText = computed(() => {
  if (!pinA.value || !pinB.value) return ''
  return formatDurationMs(pinB.value.ts - pinA.value.ts)
})

function onSelectMainLine(item: LogLineItem, e: MouseEvent): void {
  activeLine.value = item.lineNo
  const ts = extractTimestampMs(item.text)
  if (ts === null) return
  if (e.shiftKey && pinA.value) {
    pinB.value = { lineNo: item.lineNo, ts }
  } else {
    pinA.value = { lineNo: item.lineNo, ts }
    pinB.value = null
  }
}

// ---------- 下窗格：Klogg 风格过滤命中视图（同步两级缓冲虚拟滚动） ----------
const query = ref('')
const isRegex = ref(false)
const caseSensitive = ref(false)
const filtering = ref(false)
const filterMatches = shallowRef<number[]>([])
const filterTruncated = ref(false)
const filterElapsedMs = ref(0)
const filterOpen = ref(false)
const filterBox = ref<HTMLElement | null>(null)
const filterViewportH = ref(200)
const filterLines = shallowRef<LogLineItem[]>([])
const filterRenderedFirstIdx = ref(0)
const filterScaledScrollTop = ref(0)
const filterScaledVirtualTop = ref(0)
const filterMinWidthPx = ref(0)

const filterMetrics = computed(() => computeVirtualMetrics(filterMatches.value.length, ROW_H, filterViewportH.value))
const filterOffsetY = computed(() =>
  computeWindowOffsetY(
    filterRenderedFirstIdx.value,
    ROW_H,
    filterScaledScrollTop.value,
    filterScaledVirtualTop.value,
    filterMetrics.value.isScaled
  )
)

let curFilterVirtualTop = 0
let filterDomStart = 0
let filterDomEnd = -1
let filterCache: { startIdx: number; lines: LogLineItem[] } = { startIdx: 0, lines: [] }
let filterGen = 0
let filterFetching = false
let filterFetchPending = false

function getFilterVisibleRange(): { visStart: number; visEnd: number } {
  const total = filterMatches.value.length
  if (total <= 0) return { visStart: 0, visEnd: -1 }
  const visStart = Math.max(0, Math.floor(curFilterVirtualTop / ROW_H))
  const visEnd = Math.min(total - 1, Math.ceil((curFilterVirtualTop + filterViewportH.value) / ROW_H))
  return { visStart, visEnd }
}

function syncFilterDomSlice(force = false): void {
  const total = filterMatches.value.length
  if (total <= 0) {
    if (filterLines.value.length > 0) {
      filterDomStart = 0
      filterDomEnd = -1
      filterRenderedFirstIdx.value = 0
      filterLines.value = []
    }
    return
  }
  const { visStart, visEnd } = getFilterVisibleRange()
  if (
    !force &&
    filterLines.value.length > 0 &&
    isBufferCovering(filterDomStart, filterDomEnd, visStart, visEnd, total, DOM_MARGIN)
  ) {
    return
  }
  const wantStart = Math.max(0, visStart - DOM_OVERSCAN)
  const wantEnd = Math.min(total - 1, visEnd + DOM_OVERSCAN)
  const cacheEnd = filterCache.startIdx + filterCache.lines.length - 1
  const sliceStart = Math.max(wantStart, filterCache.startIdx)
  const sliceEnd = Math.min(wantEnd, cacheEnd)
  if (sliceStart <= sliceEnd && filterCache.lines.length > 0) {
    const relStart = sliceStart - filterCache.startIdx
    const relEnd = sliceEnd - filterCache.startIdx + 1
    filterDomStart = sliceStart
    filterDomEnd = sliceEnd
    filterRenderedFirstIdx.value = sliceStart
    filterLines.value = filterCache.lines.slice(relStart, relEnd)
  } else {
    filterDomStart = 0
    filterDomEnd = -1
    filterRenderedFirstIdx.value = 0
    filterLines.value = []
  }
}

async function fetchFilterBufferFor(visStart: number, visEnd: number, gen: number): Promise<boolean> {
  const total = filterMatches.value.length
  if (total <= 0) return false
  const fetchStart = Math.max(0, visStart - FETCH_OVERSCAN)
  const fetchEnd = Math.min(total - 1, visEnd + FETCH_OVERSCAN)
  const slice = filterMatches.value.slice(fetchStart, fetchEnd + 1)
  if (!slice.length) return false
  const res = await call<{ ok: boolean; lines: LogLineItem[] }>('batch', { lineNos: slice })
  if (gen !== filterGen || !res.ok) return false
  filterCache = { startIdx: fetchStart, lines: res.lines }
  growMinWidth(res.lines, filterMinWidthPx)
  return true
}

function ensureFilterCache(force = false): void {
  const total = filterMatches.value.length
  if (total <= 0) return
  const { visStart, visEnd } = getFilterVisibleRange()
  const cacheEnd = filterCache.startIdx + filterCache.lines.length - 1
  if (!force && isBufferCovering(filterCache.startIdx, cacheEnd, visStart, visEnd, total, FETCH_MARGIN)) {
    return
  }
  if (filterFetching) {
    filterFetchPending = true
    return
  }
  const gen = filterGen
  filterFetching = true
  filterFetchPending = false
  void fetchFilterBufferFor(visStart, visEnd, gen).then((ok) => {
    if (gen !== filterGen) return
    filterFetching = false
    if (ok) syncFilterDomSlice(true)
    if (filterFetchPending) {
      filterFetchPending = false
      ensureFilterCache()
    }
  })
}

function onFilterScroll(): void {
  const box = filterBox.value
  if (!box) return
  if (box.clientHeight > 0 && box.clientHeight !== filterViewportH.value) {
    filterViewportH.value = box.clientHeight
  }
  const m = filterMetrics.value
  curFilterVirtualTop = scrollTopToVirtualTop(box.scrollTop, m)
  if (m.isScaled) {
    filterScaledScrollTop.value = box.scrollTop
    filterScaledVirtualTop.value = curFilterVirtualTop
  }
  syncFilterDomSlice()
  ensureFilterCache()
}

function resetFilterView(): void {
  filterGen += 1
  filterFetching = false
  filterFetchPending = false
  filterCache = { startIdx: 0, lines: [] }
  filterDomStart = 0
  filterDomEnd = -1
  curFilterVirtualTop = 0
  filterRenderedFirstIdx.value = 0
  filterScaledScrollTop.value = 0
  filterScaledVirtualTop.value = 0
  filterMinWidthPx.value = 0
  filterLines.value = []
}

async function runFilter(): Promise<void> {
  if (!filePath.value || totalLines.value === 0) return
  const q = query.value.trim()
  if (!q) {
    filterMatches.value = []
    resetFilterView()
    filterOpen.value = false
    return
  }
  filtering.value = true
  try {
    const res = await call<{ ok: boolean; matches: number[]; truncated: boolean; elapsedMs: number; error?: string }>(
      'filter',
      { query: q, isRegex: isRegex.value, caseSensitive: caseSensitive.value }
    )
    if (!res.ok) {
      ElMessage.warning(res.error ?? t('logViewer.filterFailed'))
      return
    }
    resetFilterView()
    filterMatches.value = res.matches
    filterTruncated.value = res.truncated
    filterElapsedMs.value = res.elapsedMs
    filterOpen.value = true
    if (filterBox.value) filterBox.value.scrollTop = 0
    if (res.matches.length > 0) {
      const gen = filterGen
      const { visStart, visEnd } = getFilterVisibleRange()
      const ok = await fetchFilterBufferFor(visStart, visEnd, gen)
      if (ok && gen === filterGen) syncFilterDomSlice(true)
    }
  } finally {
    filtering.value = false
  }
}

async function exportFiltered(): Promise<void> {
  if (!filterMatches.value.length) return
  const res = await call<{ ok: boolean; path?: string; error?: string }>('export', {
    lineNos: filterMatches.value
  })
  if (res.ok && res.path) ElMessage.success(t('logViewer.exported', { path: res.path }))
  else if (res.error) ElMessage.warning(res.error)
}

// ---------- 文件加载 & Tail -f ----------
function resetMainView(): void {
  mainGen += 1
  mainFetching = false
  mainFetchPending = false
  mainCache = { startIdx: 0, lines: [] }
  mainDomStart = 0
  mainDomEnd = -1
  curMainScrollTop = 0
  curMainVirtualTop = 0
  expectedMainScrollTop = null
  mainRenderedFirstIdx.value = 0
  mainScaledScrollTop.value = 0
  mainScaledVirtualTop.value = 0
  mainMinWidthPx.value = 0
  mainLines.value = []
  activeLine.value = -1
  flashLine.value = -1
}

async function openPath(p: string): Promise<void> {
  if (!p.trim()) return
  busy.value = true
  try {
    const res = await call<LogOpenRes>('open', { path: p.trim(), encoding: enc.value })
    if (!res.ok) {
      ElMessage.warning(res.error ?? t('logViewer.openFailed'))
      return
    }
    filePath.value = res.path
    fileSize.value = res.size
    totalLines.value = res.totalLines
    pinA.value = null
    pinB.value = null
    filterMatches.value = []
    resetFilterView()
    filterOpen.value = false
    resetMainView()
    if (mainBox.value) {
      if (mainBox.value.clientHeight > 0) mainViewportH.value = mainBox.value.clientHeight
      mainBox.value.scrollTop = 0
    }
    if (res.totalLines > 0) {
      const gen = mainGen
      const { visStart, visEnd } = getMainVisibleRange()
      const ok = await fetchMainBufferFor(visStart, visEnd, gen)
      if (ok && gen === mainGen) syncMainDomSlice(true)
    }
    syncScaledWheelListener()
    if (tailLive.value) await call('watch', { enabled: true })
  } finally {
    busy.value = false
  }
}

async function pickAndOpen(): Promise<void> {
  const picked = await call<{ ok: boolean; path?: string }>('pick')
  if (picked.ok && picked.path) await openPath(picked.path)
}

async function loadRecent(): Promise<void> {
  recentLogs.value = await call<LogRecentItem[]>('recent')
}

watch(tailLive, async (enabled) => {
  if (!filePath.value) return
  await call('watch', { enabled })
  if (enabled && totalLines.value > 0) {
    applyMainVirtualTop(mainMetrics.value.maxVirtualTop, true)
  }
})

watch(enc, () => {
  if (filePath.value) void openPath(filePath.value)
})

function fmtSize(sz: number): string {
  if (sz < 1024) return `${sz} B`
  if (sz < 1024 * 1024) return `${(sz / 1024).toFixed(1)} KB`
  if (sz < 1024 * 1024 * 1024) return `${(sz / (1024 * 1024)).toFixed(2)} MB`
  return `${(sz / (1024 * 1024 * 1024)).toFixed(2)} GB`
}

// ---------- 拖放日志文件 ----------
function onDragOver(e: DragEvent): void {
  if (!e.dataTransfer?.types.includes('Files')) return
  e.preventDefault()
  dropOver.value = true
}

async function onDrop(e: DragEvent): Promise<void> {
  if (!e.dataTransfer?.types.includes('Files')) return
  e.preventDefault()
  dropOver.value = false
  const f = e.dataTransfer.files[0]
  if (!f) return
  try {
    const p = window.api.dragPath(f)
    if (p) await openPath(p)
  } catch {
    /* ignore */
  }
}

// ---------- 监听 tail 追加事件 & 窗口尺寸变化 ----------
let offEvent: (() => void) | null = null
let resizeObs: ResizeObserver | null = null
onMounted(() => {
  void loadRecent()
  if (typeof ResizeObserver !== 'undefined') {
    resizeObs = new ResizeObserver(() => {
      if (mainBox.value && mainBox.value.clientHeight > 0 && mainBox.value.clientHeight !== mainViewportH.value) {
        mainViewportH.value = mainBox.value.clientHeight
        syncMainDomSlice()
        ensureMainCache()
      }
      if (filterBox.value && filterBox.value.clientHeight > 0 && filterBox.value.clientHeight !== filterViewportH.value) {
        filterViewportH.value = filterBox.value.clientHeight
        syncFilterDomSlice()
        ensureFilterCache()
      }
    })
    if (mainBox.value) resizeObs.observe(mainBox.value)
  }
  syncScaledWheelListener()
  offEvent = window.api.on('logviewer', props.panelId, 'appended', (data) => {
    const info = data as { totalLines: number; size: number }
    const prevLines = totalLines.value
    const wasNearBottom = mainMetrics.value.maxVirtualTop - curMainVirtualTop <= ROW_H * 4
    totalLines.value = info.totalLines
    fileSize.value = info.size
    const truncated = info.totalLines < prevLines
    if (truncated) {
      mainCache = { startIdx: 0, lines: [] }
      applyMainVirtualTop(0, true)
      return
    }
    if (tailLive.value && wasNearBottom && mainBox.value) {
      applyMainVirtualTop(mainMetrics.value.maxVirtualTop, false)
      ensureMainCache(true)
    } else if (mainCache.startIdx + mainCache.lines.length >= Math.max(0, prevLines - 2)) {
      ensureMainCache(true)
    }
  })
})

watch(filterOpen, (open) => {
  if (open) {
    void nextTick(() => {
      if (filterBox.value) {
        resizeObs?.observe(filterBox.value)
        if (filterBox.value.clientHeight > 0) {
          filterViewportH.value = filterBox.value.clientHeight
          syncFilterDomSlice()
          ensureFilterCache()
        }
      }
    })
  }
})

onBeforeUnmount(() => {
  offEvent?.()
  resizeObs?.disconnect()
  if (flashTimer) clearTimeout(flashTimer)
  if (scaledWheelAttached && mainBox.value) {
    mainBox.value.removeEventListener('wheel', onMainScaledWheel)
    scaledWheelAttached = false
  }
})
</script>

<template>
  <div
    class="panel logv-root"
    :class="{ 'drop-over': dropOver }"
    @dragover="onDragOver"
    @dragleave="dropOver = false"
    @drop="onDrop"
  >
    <!-- 顶栏：文件打开 / 最近串口SSH日志 / 编码 / Tail / 高亮规则 / 跳行 -->
    <div class="logv-toolbar">
      <el-button type="primary" size="small" :icon="FolderOpened" :loading="busy" @click="pickAndOpen">
        {{ t('logViewer.openFile') }}
      </el-button>
      <el-dropdown trigger="click" @visible-change="(v: boolean) => v && loadRecent()" @command="openPath">
        <el-button size="small" plain>{{ t('logViewer.recentLogs') }} ▾</el-button>
        <template #dropdown>
          <el-dropdown-menu class="recent-menu">
            <el-dropdown-item v-if="recentLogs.length === 0" disabled>{{ t('logViewer.noRecent') }}</el-dropdown-item>
            <el-dropdown-item v-for="r in recentLogs" :key="r.path" :command="r.path">
              <span class="rec-tag" :class="r.source">{{ r.source.toUpperCase() }}</span>
              <span class="rec-name mono">{{ r.name }}</span>
              <span class="rec-size">{{ fmtSize(r.size) }}</span>
            </el-dropdown-item>
          </el-dropdown-menu>
        </template>
      </el-dropdown>

      <el-select v-model="enc" size="small" style="width: 120px">
        <el-option v-for="e in ENCODINGS" :key="e.value" :value="e.value" :label="e.label" />
      </el-select>

      <el-button size="small" text :icon="Refresh" :disabled="!filePath" :title="t('logViewer.reload')" @click="openPath(filePath)" />
      <el-checkbox v-model="tailLive" size="small" :disabled="!filePath">{{ t('logViewer.tailFollow') }}</el-checkbox>

      <el-popover placement="bottom-start" :width="320" trigger="click">
        <template #reference>
          <el-button size="small" text :icon="MagicStick">{{ t('logViewer.highlights') }}</el-button>
        </template>
        <div class="hl-pop">
          <div v-for="r in rules" :key="r.id" class="hl-item">
            <el-checkbox v-model="r.enabled" size="small" />
            <span class="hl-swatch" :style="{ background: r.color }" />
            <span class="hl-pat mono">{{ r.pattern }}</span>
            <el-button size="small" text type="danger" @click="removeRule(r.id)">✕</el-button>
          </div>
          <div class="hl-add">
            <input v-model="newRuleColor" type="color" class="hl-color-pick" />
            <el-input v-model="newRulePattern" size="small" :placeholder="t('logViewer.addHighlightPlaceholder')" @keydown.enter="addRule" />
            <el-button size="small" type="primary" @click="addRule">+</el-button>
          </div>
        </div>
      </el-popover>

      <span class="tb-spacer" />
      <el-input
        v-model="gotoInput"
        size="small"
        class="mono"
        style="width: 110px"
        :placeholder="t('logViewer.gotoLine')"
        @keydown.enter="onGotoEnter"
      />
    </div>

    <!-- 路径条 -->
    <div class="logv-pathbar">
      <el-input
        v-model="filePath"
        size="small"
        class="path-input mono"
        :placeholder="t('logViewer.pathPlaceholder')"
        clearable
        @change="openPath(filePath)"
      />
    </div>

    <!-- 上窗格：全量日志虚拟滚动区（可聚焦，支持上下键/翻页平滑浏览上下文） -->
    <div
      ref="mainBox"
      class="logv-scroller main-pane mono"
      tabindex="0"
      @scroll.passive="onMainScroll"
      @keydown="onMainKeydown"
    >
      <div v-if="totalLines === 0" class="empty-hint">{{ t('logViewer.emptyHint') }}</div>
      <div v-else class="v-spacer" :style="{ height: `${mainMetrics.spacerH}px` }">
        <div
          class="v-window"
          :style="{
            transform: `translate3d(0, ${mainOffsetY}px, 0)`,
            minWidth: mainMinWidthPx > 0 ? `${mainMinWidthPx}px` : '100%'
          }"
        >
          <div
            v-for="item in mainLines"
            :key="item.lineNo"
            class="lrow"
            :class="{
              active: activeLine === item.lineNo,
              flash: flashLine === item.lineNo,
              pinned: pinA?.lineNo === item.lineNo || pinB?.lineNo === item.lineNo
            }"
            :style="rowStyle(item.text)"
            @click="onSelectMainLine(item, $event)"
          >
            <span class="l-no">{{ item.lineNo }}</span>
            <span class="l-txt">{{ item.text }}</span>
          </div>
        </div>
      </div>
    </div>

    <!-- 中间过滤工具条（Klogg 风格布尔/正则搜索） -->
    <div class="filter-bar">
      <el-input
        v-model="query"
        size="small"
        class="filter-input mono"
        clearable
        :placeholder="t('logViewer.filterPlaceholder')"
        @keydown.enter="runFilter"
      />
      <el-checkbox v-model="isRegex" size="small">{{ t('logViewer.regex') }}</el-checkbox>
      <el-checkbox v-model="caseSensitive" size="small">{{ t('logViewer.caseSensitive') }}</el-checkbox>
      <el-button size="small" type="primary" :icon="Search" :loading="filtering" :disabled="!filePath" @click="runFilter">
        {{ t('logViewer.filterBtn') }}
      </el-button>
      <span v-if="filterOpen" class="filter-stat">
        {{ t('logViewer.matchStat', { count: filterMatches.length, ms: filterElapsedMs }) }}
        <template v-if="filterTruncated"> ({{ t('logViewer.truncated') }})</template>
      </span>
      <el-button
        v-if="filterOpen && filterMatches.length"
        size="small"
        text
        :icon="Download"
        @click="exportFiltered"
      >
        {{ t('logViewer.exportFiltered') }}
      </el-button>
      <el-button v-if="filterOpen" size="small" text @click="filterOpen = false">✕</el-button>
    </div>

    <!-- 下窗格：Klogg 过滤结果分屏（点击预取上下文并跳原文） -->
    <div v-if="filterOpen" ref="filterBox" class="logv-scroller filter-pane mono" @scroll.passive="onFilterScroll">
      <div v-if="filterMatches.length === 0" class="empty-hint">{{ t('logViewer.noMatches') }}</div>
      <div v-else class="v-spacer" :style="{ height: `${filterMetrics.spacerH}px` }">
        <div
          class="v-window"
          :style="{
            transform: `translate3d(0, ${filterOffsetY}px, 0)`,
            minWidth: filterMinWidthPx > 0 ? `${filterMinWidthPx}px` : '100%'
          }"
        >
          <div
            v-for="item in filterLines"
            :key="item.lineNo"
            class="lrow f-hit"
            :class="{ active: activeLine === item.lineNo }"
            :style="rowStyle(item.text)"
            @click="jumpToLine(item.lineNo)"
          >
            <span class="l-no">{{ item.lineNo }}</span>
            <span class="l-txt">{{ item.text }}</span>
          </div>
        </div>
      </div>
    </div>

    <!-- 底部状态栏（含 Δt 耗时差显示） -->
    <div class="logv-status mono">
      <span class="st-group">
        <span>{{ t('logViewer.totalLines', { count: totalLines.toLocaleString() }) }}</span>
        <span class="sep">|</span>
        <span>{{ fmtSize(fileSize) }}</span>
        <span v-if="tailLive" class="tail-badge">● TAIL LIVE</span>
      </span>
      <span class="st-group">
        <template v-if="pinA && pinB">
          <el-icon><Timer /></el-icon>
          <span class="delta-badge">L{{ pinA.lineNo }} → L{{ pinB.lineNo }}: {{ deltaText }}</span>
        </template>
        <template v-else-if="pinA">
          <span class="delta-hint">{{ t('logViewer.deltaShiftHint', { line: pinA.lineNo }) }}</span>
        </template>
        <template v-else>
          <span class="delta-hint">{{ t('logViewer.deltaTip') }}</span>
        </template>
      </span>
    </div>
  </div>
</template>

<style scoped>
.logv-root {
  display: flex;
  flex-direction: column;
  block-size: 100%;
  min-block-size: 0;
  padding: 0;
  overflow: clip;
  background: var(--el-bg-color-page);
}
.logv-toolbar {
  display: flex;
  align-items: safe center;
  gap: 6px;
  flex-wrap: wrap;
  padding: 5px 8px;
  background: var(--el-fill-color-lighter);
  border-block-end: 1px solid var(--el-border-color-lighter);
  flex-shrink: 0;
}
.tb-spacer {
  margin-inline-start: auto;
}
.logv-pathbar {
  display: flex;
  align-items: center;
  padding: 2px 8px;
  background: var(--el-fill-color-extra-light);
  border-block-end: 1px solid var(--el-border-color-lighter);
  flex-shrink: 0;
}
.path-input :deep(.el-input__wrapper) {
  background: transparent;
  box-shadow: none !important;
  padding-inline: 2px;
}
.mono {
  font-family: var(--font-mono);
}
.logv-scroller {
  overflow: scroll;
  overflow-anchor: none;
  contain: layout style paint;
  overscroll-behavior: contain;
  scrollbar-width: thin;
  scrollbar-color: rgba(144, 147, 153, 0.45) transparent;
  font-size: 12px;
  line-height: 22px;
  color: var(--el-text-color-regular);
  outline: none;
}
.main-pane {
  flex: 1 1 0;
  min-block-size: 140px;
}
.filter-pane {
  flex: 0 0 34%;
  min-block-size: 110px;
  background: var(--el-bg-color);
}
.v-spacer {
  position: relative;
  inline-size: 100%;
}
.v-window {
  position: absolute;
  inset-block-start: 0;
  inset-inline-start: 0;
  inline-size: max-content;
  min-inline-size: 100%;
  will-change: transform;
}
.lrow {
  display: grid;
  grid-template-columns: 72px minmax(0, 1fr);
  align-items: center;
  block-size: 22px;
  cursor: pointer;
}
.lrow:hover {
  background: var(--el-fill-color-light);
}
.lrow.active {
  box-shadow: inset 0 0 0 1px var(--el-color-primary-light-5);
}
.lrow.pinned .l-no {
  color: #e3b341;
  font-weight: 700;
}
.lrow.flash {
  box-shadow: inset 0 0 0 2px var(--el-color-primary);
}
.l-no {
  padding-inline: 8px;
  text-align: end;
  color: var(--el-text-color-placeholder);
  background: var(--el-fill-color-extra-light);
  border-inline-end: 1px solid var(--el-border-color-extra-light);
  user-select: none;
}
.l-txt {
  padding-inline: 8px;
  white-space: pre;
}
.empty-hint {
  padding: 20px;
  text-align: center;
  font-size: 12px;
  color: var(--el-text-color-secondary);
}
.filter-bar {
  display: flex;
  align-items: safe center;
  gap: 8px;
  padding: 5px 8px;
  background: var(--el-fill-color-lighter);
  border-block: 1px solid var(--el-border-color-lighter);
  flex-shrink: 0;
  flex-wrap: wrap;
}
.filter-input {
  flex: 1 1 260px;
  min-inline-size: 180px;
}
.filter-stat {
  font-size: 12px;
  color: var(--el-color-primary);
}
.logv-status {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  padding: 3px 10px;
  font-size: 11px;
  color: var(--el-text-color-secondary);
  background: var(--el-fill-color-darker);
  border-block-start: 1px solid var(--el-border-color-lighter);
  flex-shrink: 0;
}
.st-group {
  display: inline-flex;
  align-items: center;
  gap: 6px;
}
.sep {
  opacity: 0.4;
}
.tail-badge {
  color: #7ee787;
  font-weight: 600;
}
.delta-badge {
  color: #e3b341;
  font-weight: 600;
}
.delta-hint {
  opacity: 0.8;
}
.rec-tag {
  display: inline-block;
  padding: 0 4px;
  margin-inline-end: 6px;
  border-radius: 3px;
  font-size: 10px;
  font-weight: 700;
}
.rec-tag.serial {
  background: rgba(88, 166, 255, 0.2);
  color: #58a6ff;
}
.rec-tag.ssh {
  background: rgba(126, 231, 135, 0.2);
  color: #7ee787;
}
.rec-name {
  margin-inline-end: 8px;
}
.rec-size {
  margin-inline-start: auto;
  font-size: 11px;
  color: var(--el-text-color-secondary);
}
.hl-pop {
  display: flex;
  flex-direction: column;
  gap: 6px;
}
.hl-item {
  display: flex;
  align-items: center;
  gap: 6px;
  font-size: 12px;
}
.hl-swatch {
  inline-size: 10px;
  block-size: 10px;
  border-radius: 50%;
  flex-shrink: 0;
}
.hl-pat {
  flex: 1;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.hl-add {
  display: flex;
  align-items: center;
  gap: 6px;
  margin-block-start: 4px;
}
.hl-color-pick {
  inline-size: 24px;
  block-size: 24px;
  border: none;
  background: none;
  cursor: pointer;
}
</style>

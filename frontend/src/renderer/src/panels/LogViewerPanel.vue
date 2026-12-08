<script setup lang="ts">
/**
 * 超大日志分析器（对标 Klogg + Notepad++）：
 * - 磁盘稀疏索引 + 两级缓冲虚拟滚动（IPC 预取缓存 + DOM 滞回切片 + 百万行比例映射）
 * - Tauri v2 原生系统文件拖放（跨 Windows/macOS/Linux 稳定拖入）
 * - 统一单栏搜索/过滤（Ctrl+F 聚焦，F3/Shift+F3 上下跳转，按需展开下方命中列表，支持 AND/OR/NOT/引号短语/正则/全词/排除）
 * - Notepad++ 风格右键 5 色多样式词级内联高亮 + 样式胶囊快速跳下一处
 * - 书签（点击行号或 Ctrl+F2，F2/Shift+F2 跳转与导出）、上下分屏拖拽调高、字号缩放、Tail -f 实时追踪与嵌入式 Δt 耗时差
 */
import { computed, nextTick, onBeforeUnmount, onMounted, reactive, ref, shallowRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { usePanelMessage } from '@renderer/composables/panelOverlays'
import { usePanelDocument } from '@renderer/composables/usePanelWindow'
import { useNativeFileDrop } from '@renderer/composables/useNativeFileDrop'
import {
  ArrowDown,
  ArrowUp,
  Clock,
  CopyDocument,
  Download,
  FolderOpened,
  List,
  MagicStick,
  Refresh,
  Search,
  Star,
  StarFilled,
  Timer
} from '@element-plus/icons-vue'
import type { DiffEncoding } from '../../../shared/diff'
import {
  buildSearchHighlightRegexes,
  computeVirtualMetrics,
  computeWindowOffsetY,
  DEFAULT_HIGHLIGHT_RULES,
  escapeRegexLiteral,
  extractTimestampMs,
  extractWordAtOffset,
  formatDurationMs,
  isBufferCovering,
  LOG_STYLE_SLOTS,
  scrollTopToVirtualTop,
  tokenizeLogLine,
  virtualTopToScrollTop,
  type HighlightRule,
  type InlineHighlightMatcher,
  type LogLineItem,
  type LogOpenRes,
  type LogRecentItem,
  type LogTextSegment,
  type StyleSlotId,
  type StyleTokenMark
} from '../../../shared/logviewer'
import { ENCODINGS } from '../composables/useDiff'

const props = defineProps<{ panelId: string }>()
const ElMessage = usePanelMessage()
const { t } = useI18n()
const ownerDocument = usePanelDocument()

function call<T>(action: string, payload: unknown = {}): Promise<T> {
  return window.api.invoke('logviewer', action, props.panelId, payload) as Promise<T>
}

// ---------- 虚拟滚动与字号常量 ----------
const fontSize = ref(12)
const rowH = computed(() => fontSize.value + 10)
const DOM_OVERSCAN = 28
const DOM_MARGIN = 10
const FETCH_OVERSCAN = 120
const FETCH_MARGIN = 45
const EMPTY_STYLE: Record<string, string> = {}

// ---------- 文件状态 ----------
const rootRef = ref<HTMLElement | null>(null)
const filePath = ref('')
const enc = ref<DiffEncoding>('auto')
const detectedEnc = ref('')
const fileSize = ref(0)
const totalLines = ref(0)
const busy = ref(false)
const tailLive = ref(false)
const recentLogs = ref<LogRecentItem[]>([])
const dropOver = ref(false)

// ---------- 持久化偏好：自定义高亮规则 + 搜索历史 ----------
const rules = ref<HighlightRule[]>(DEFAULT_HIGHLIGHT_RULES.map((r) => ({ ...r })))
const newRulePattern = ref('')
const newRuleColor = ref('#d2a8ff')
const newRuleRegex = ref(false)
const queryHistory = ref<string[]>([])

async function loadPrefs(): Promise<void> {
  try {
    const saved = await call<{ rules?: HighlightRule[]; history?: string[] }>('prefs:get')
    if (Array.isArray(saved?.rules) && saved.rules.length > 0) {
      rules.value = saved.rules.map((r) => ({ ...r }))
    }
    if (Array.isArray(saved?.history)) {
      queryHistory.value = saved.history.filter((s) => typeof s === 'string' && s.trim()).slice(0, 15)
    }
  } catch {
    /* 首次无偏好忽略 */
  }
}

function persistPrefs(): void {
  void call('prefs:set', {
    rules: JSON.parse(JSON.stringify(rules.value)),
    history: queryHistory.value.slice(0, 15)
  }).catch(() => {})
}

function addRule(): void {
  const p = newRulePattern.value.trim()
  if (!p) return
  rules.value.push({
    id: `custom-${Date.now()}`,
    pattern: p,
    color: newRuleColor.value,
    bg: `${newRuleColor.value}28`,
    enabled: true,
    isRegex: newRuleRegex.value
  })
  newRulePattern.value = ''
  persistPrefs()
}

function removeRule(id: string): void {
  rules.value = rules.value.filter((r) => r.id !== id)
  persistPrefs()
}

// ---------- Notepad++ 风格 5 色临时样式高亮 ----------
const styleMarks = ref<StyleTokenMark[]>([])

function styleSlotOf(slot: StyleSlotId) {
  return LOG_STYLE_SLOTS.find((s) => s.id === slot) ?? LOG_STYLE_SLOTS[0]
}

function setTokenStyle(token: string, slot: StyleSlotId): void {
  const clean = token.trim()
  if (!clean) return
  const lower = clean.toLowerCase()
  const existing = styleMarks.value.find((m) => m.text.toLowerCase() === lower)
  if (existing && existing.slot === slot) {
    // 再次点同一槽位即取消该词高亮
    styleMarks.value = styleMarks.value.filter((m) => m.text.toLowerCase() !== lower)
    return
  }
  const next = styleMarks.value.filter((m) => m.text.toLowerCase() !== lower)
  next.push({ text: clean, slot })
  styleMarks.value = next
}

function removeTokenStyle(token: string): void {
  const lower = token.trim().toLowerCase()
  styleMarks.value = styleMarks.value.filter((m) => m.text.toLowerCase() !== lower)
}

function clearAllTokenStyles(): void {
  styleMarks.value = []
}

function findTokenStyleSlot(token: string): StyleSlotId | null {
  const lower = token.trim().toLowerCase()
  if (!lower) return null
  return styleMarks.value.find((m) => m.text.toLowerCase() === lower)?.slot ?? null
}

/** 点击样式胶囊：在主视图跳到该词下一处（支持大文件全盘定位） */
async function jumpToNextToken(token: string): Promise<void> {
  if (!filePath.value || totalLines.value === 0 || !token.trim()) return
  const res = await call<{ ok: boolean; matches: number[] }>('filter', {
    query: token,
    isRegex: false,
    caseSensitive: false,
    wholeWord: false,
    invert: false
  })
  if (!res.ok || !res.matches.length) {
    ElMessage.info(t('logViewer.noMatches'))
    return
  }
  const cur = activeLine.value > 0 ? activeLine.value : 0
  const nextLine = res.matches.find((ln) => ln > cur) ?? res.matches[0]
  await jumpToLine(nextLine)
}

// ---------- 编译高亮匹配器（行级淡底色 + 词级多色内联渲染） ----------
const compiledRowTints = computed(() => {
  const out: Array<{ test: (line: string) => boolean; style: Record<string, string> }> = []
  for (const r of rules.value) {
    if (!r.enabled || !r.pattern.trim()) continue
    const style: Record<string, string> = { backgroundColor: r.bg }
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

function rowTintStyle(text: string): Record<string, string> {
  for (const r of compiledRowTints.value) {
    if (r.test(text)) return r.style
  }
  return EMPTY_STYLE
}

// ---------- 统一搜索/过滤状态 ----------
const searchInputRef = ref<{ focus?: () => void; select?: () => void } | null>(null)
const query = ref('')
const isRegex = ref(false)
const caseSensitive = ref(false)
const wholeWord = ref(false)
const invertMatch = ref(false)
const filtering = ref(false)
const filterMatches = shallowRef<number[]>([])
const filterTruncated = ref(false)
const filterElapsedMs = ref(0)
const hasRunQuery = ref(false)
const activeMatchIdx = ref(-1)
const filterOpen = ref(false)
const filterPaneHeight = ref(230)
let lastQuerySig = ''

function currentQuerySig(): string {
  return JSON.stringify([query.value.trim(), isRegex.value, caseSensitive.value, wholeWord.value, invertMatch.value])
}

const baseInlineMatchers = computed<InlineHighlightMatcher[]>(() => {
  const out: InlineHighlightMatcher[] = []

  // 1. 当前搜索词（除非是反向排除模式）
  const activeQ = query.value.trim()
  if (activeQ && !invertMatch.value) {
    const searchRes = buildSearchHighlightRegexes(activeQ, isRegex.value, caseSensitive.value, wholeWord.value)
    for (const re of searchRes) {
      out.push({ re, priority: 30, className: 'hl-search' })
    }
  }

  // 2. Notepad++ 样式 1~5 词级标记
  for (const mark of styleMarks.value) {
    const def = styleSlotOf(mark.slot)
    try {
      out.push({
        re: new RegExp(escapeRegexLiteral(mark.text), 'gi'),
        priority: 20,
        className: 'hl-token',
        style: {
          color: def.color,
          backgroundColor: def.bg,
          boxShadow: `inset 0 0 0 1px ${def.border}`
        }
      })
    } catch {
      /* ignore */
    }
  }

  // 3. 高亮规则词级着色
  for (const r of rules.value) {
    if (!r.enabled || !r.pattern.trim()) continue
    try {
      const src = r.isRegex ? r.pattern : escapeRegexLiteral(r.pattern)
      out.push({
        re: new RegExp(src, 'gi'),
        priority: 10,
        className: 'hl-rule',
        style: { color: r.color, fontWeight: '600' }
      })
    } catch {
      /* ignore */
    }
  }

  return out
})

const focusedInlineMatchers = computed<InlineHighlightMatcher[]>(() =>
  baseInlineMatchers.value.map((m) =>
    m.className === 'hl-search' ? { ...m, className: 'hl-search-active' } : m
  )
)

function renderSegments(line: LogLineItem, isFocusedHit: boolean): LogTextSegment[] {
  const matchers = isFocusedHit ? focusedInlineMatchers.value : baseInlineMatchers.value
  if (matchers.length === 0) return [{ text: line.text }]
  return tokenizeLogLine(line.text, matchers)
}

function growMinWidth(lines: LogLineItem[], target: { value: number }): void {
  let maxLen = 0
  for (const it of lines) {
    if (it.text.length > maxLen) maxLen = it.text.length
  }
  if (maxLen > 80) {
    const charW = fontSize.value * 0.64
    const est = Math.min(24_000, Math.ceil(maxLen * charW) + 100)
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

const mainMetrics = computed(() => computeVirtualMetrics(totalLines.value, rowH.value, mainViewportH.value))
const mainOffsetY = computed(() =>
  computeWindowOffsetY(
    mainRenderedFirstIdx.value,
    rowH.value,
    mainScaledScrollTop.value,
    mainScaledVirtualTop.value,
    mainMetrics.value.isScaled
  )
)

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
  const rh = rowH.value
  const visStart = Math.max(0, Math.floor(curMainVirtualTop / rh))
  const visEnd = Math.min(total - 1, Math.ceil((curMainVirtualTop + mainViewportH.value) / rh))
  return { visStart, visEnd }
}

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
  closeContextMenu()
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

function adjustFontSize(delta: number): void {
  const next = Math.max(10, Math.min(22, fontSize.value + delta))
  if (next === fontSize.value) return
  const prevTopLine = Math.floor(curMainVirtualTop / rowH.value)
  fontSize.value = next
  nextTick(() => {
    applyMainVirtualTop(prevTopLine * rowH.value, true)
    if (filterOpen.value) syncFilterDomSlice(true)
  })
}

function onMainWheel(e: WheelEvent): void {
  if (e.ctrlKey || e.metaKey) {
    e.preventDefault()
    adjustFontSize(e.deltaY < 0 ? 1 : -1)
    return
  }
  const m = mainMetrics.value
  if (!m.isScaled) return
  if (Math.abs(e.deltaY) < Math.abs(e.deltaX)) return
  e.preventDefault()
  let dy = e.deltaY
  if (e.deltaMode === 1) dy *= rowH.value
  else if (e.deltaMode === 2) dy *= mainViewportH.value
  applyMainVirtualTop(curMainVirtualTop + dy)
}

async function jumpToLine(lineNo: number, focusMain = true): Promise<void> {
  const box = mainBox.value
  if (!box || totalLines.value === 0) return
  if (box.clientHeight > 0) mainViewportH.value = box.clientHeight

  const rh = rowH.value
  const clamped = Math.max(1, Math.min(lineNo, totalLines.value))
  const m = mainMetrics.value
  const targetVTop = Math.max(
    0,
    Math.min((clamped - 1) * rh - Math.floor(mainViewportH.value / 2) + Math.floor(rh / 2), m.maxVirtualTop)
  )
  const visStart = Math.max(0, Math.floor(targetVTop / rh))
  const visEnd = Math.min(totalLines.value - 1, Math.ceil((targetVTop + mainViewportH.value) / rh))
  const cacheEnd = mainCache.startIdx + mainCache.lines.length - 1
  const gen = mainGen
  const myJump = ++jumpSeq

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
  const rh = rowH.value
  const visibleRows = Math.max(1, Math.floor(mainViewportH.value / rh))
  const visFirst = Math.floor(curMainVirtualTop / rh) + 1
  const visLast = Math.min(totalLines.value, Math.floor((curMainVirtualTop + mainViewportH.value - 1) / rh) + 1)
  const activeVisible = activeLine.value >= visFirst && activeLine.value <= visLast

  if (e.key === 'ArrowDown') {
    e.preventDefault()
    if (activeVisible) {
      const next = Math.min(totalLines.value, activeLine.value + 1)
      activeLine.value = next
      const lookaheadBottom = (next + 1) * rh
      if (lookaheadBottom > curMainVirtualTop + mainViewportH.value) {
        applyMainVirtualTop(lookaheadBottom - mainViewportH.value)
      }
    } else {
      applyMainVirtualTop(curMainVirtualTop + rh * 3)
    }
  } else if (e.key === 'ArrowUp') {
    e.preventDefault()
    if (activeVisible) {
      const next = Math.max(1, activeLine.value - 1)
      activeLine.value = next
      const lookaheadTop = Math.max(0, (next - 2) * rh)
      if (lookaheadTop < curMainVirtualTop) {
        applyMainVirtualTop(lookaheadTop)
      }
    } else {
      applyMainVirtualTop(curMainVirtualTop - rh * 3)
    }
  } else if (e.key === 'PageDown') {
    e.preventDefault()
    const step = Math.max(1, visibleRows - 2)
    if (activeVisible) activeLine.value = Math.min(totalLines.value, activeLine.value + step)
    applyMainVirtualTop(curMainVirtualTop + step * rh)
  } else if (e.key === 'PageUp') {
    e.preventDefault()
    const step = Math.max(1, visibleRows - 2)
    if (activeVisible) activeLine.value = Math.max(1, activeLine.value - step)
    applyMainVirtualTop(curMainVirtualTop - step * rh)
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

// ---------- 书签（Bookmarks） ----------
const bookmarks = ref<Set<number>>(new Set())
const sortedBookmarks = computed(() => [...bookmarks.value].sort((a, b) => a - b))

function toggleBookmark(lineNo: number): void {
  if (lineNo < 1 || lineNo > totalLines.value) return
  const next = new Set(bookmarks.value)
  if (next.has(lineNo)) next.delete(lineNo)
  else next.add(lineNo)
  bookmarks.value = next
}

function jumpBookmark(dir: 1 | -1): void {
  const list = sortedBookmarks.value
  if (list.length === 0) {
    ElMessage.info(t('logViewer.bookmarkEmpty'))
    return
  }
  const cur = activeLine.value
  let target: number
  if (dir === 1) {
    target = list.find((ln) => ln > cur) ?? list[0]
  } else {
    target = [...list].reverse().find((ln) => ln < cur) ?? list[list.length - 1]
  }
  void jumpToLine(target)
}

async function exportBookmarks(includeLineNumbers = true): Promise<void> {
  const list = sortedBookmarks.value
  if (!list.length) return
  const res = await call<{ ok: boolean; path?: string; error?: string }>('export', {
    lineNos: list,
    includeLineNumbers,
    prefix: 'bookmarks-log'
  })
  if (res.ok && res.path) ElMessage.success(t('logViewer.exported', { path: res.path }))
  else if (res.error) ElMessage.warning(res.error)
}

function clearBookmarks(): void {
  bookmarks.value = new Set()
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
  // 若用户正在划词选择，不打断时间基准设置
  const sel = ownerDocument.value.getSelection()?.toString()
  if (sel && sel.length > 0) return
  const ts = extractTimestampMs(item.text)
  if (ts === null) return
  if (e.shiftKey && pinA.value) {
    pinB.value = { lineNo: item.lineNo, ts }
  } else {
    pinA.value = { lineNo: item.lineNo, ts }
    pinB.value = null
  }
}

// ---------- 下窗格：Klogg 风格过滤结果（与统一搜索栏共用一份结果） ----------
const filterBox = ref<HTMLElement | null>(null)
const filterViewportH = ref(200)
const filterLines = shallowRef<LogLineItem[]>([])
const filterRenderedFirstIdx = ref(0)
const filterScaledScrollTop = ref(0)
const filterScaledVirtualTop = ref(0)
const filterMinWidthPx = ref(0)

const filterMetrics = computed(() => computeVirtualMetrics(filterMatches.value.length, rowH.value, filterViewportH.value))
const filterOffsetY = computed(() =>
  computeWindowOffsetY(
    filterRenderedFirstIdx.value,
    rowH.value,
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
  const rh = rowH.value
  const visStart = Math.max(0, Math.floor(curFilterVirtualTop / rh))
  const visEnd = Math.min(total - 1, Math.ceil((curFilterVirtualTop + filterViewportH.value) / rh))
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
  closeContextMenu()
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

function scrollFilterToMatchIndex(idx: number): void {
  if (!filterOpen.value || !filterBox.value || idx < 0 || idx >= filterMatches.value.length) return
  const rh = rowH.value
  const targetVTop = Math.max(
    0,
    Math.min(idx * rh - Math.floor(filterViewportH.value / 2) + Math.floor(rh / 2), filterMetrics.value.maxVirtualTop)
  )
  curFilterVirtualTop = targetVTop
  const targetSt = virtualTopToScrollTop(targetVTop, filterMetrics.value)
  filterBox.value.scrollTop = targetSt
  if (filterMetrics.value.isScaled) {
    filterScaledScrollTop.value = targetSt
    filterScaledVirtualTop.value = targetVTop
  }
  syncFilterDomSlice(true)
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

function recordQueryHistory(q: string): void {
  const clean = q.trim()
  if (!clean) return
  const next = [clean, ...queryHistory.value.filter((item) => item !== clean)].slice(0, 15)
  queryHistory.value = next
  persistPrefs()
}

async function executeSearch(opts: { openList?: boolean; jumpDir?: 1 | -1; focusMain?: boolean } = {}): Promise<boolean> {
  if (!filePath.value || totalLines.value === 0) return false
  const q = query.value.trim()
  if (!q) {
    filterMatches.value = []
    resetFilterView()
    hasRunQuery.value = false
    activeMatchIdx.value = -1
    lastQuerySig = ''
    filterOpen.value = false
    return false
  }
  const sig = currentQuerySig()
  filtering.value = true
  try {
    const res = await call<{ ok: boolean; matches: number[]; truncated: boolean; elapsedMs: number; error?: string }>(
      'filter',
      {
        query: q,
        isRegex: isRegex.value,
        caseSensitive: caseSensitive.value,
        wholeWord: wholeWord.value,
        invert: invertMatch.value
      }
    )
    if (!res.ok) {
      ElMessage.warning(res.error ?? t('logViewer.filterFailed'))
      return false
    }
    recordQueryHistory(q)
    resetFilterView()
    filterMatches.value = res.matches
    filterTruncated.value = res.truncated
    filterElapsedMs.value = res.elapsedMs
    hasRunQuery.value = true
    lastQuerySig = sig
    if (opts.openList) filterOpen.value = true

    if (res.matches.length === 0) {
      activeMatchIdx.value = -1
      return true
    }

    // 选择最靠近当前 activeLine 的下一处（或上一处）
    const cur = activeLine.value > 0 ? activeLine.value : 0
    let idx = 0
    if (opts.jumpDir === -1) {
      const revIdx = [...res.matches].reverse().findIndex((ln) => ln < cur)
      idx = revIdx >= 0 ? res.matches.length - 1 - revIdx : res.matches.length - 1
    } else {
      const fwdIdx = res.matches.findIndex((ln) => ln >= cur)
      idx = fwdIdx >= 0 ? fwdIdx : 0
    }
    activeMatchIdx.value = idx

    if (filterOpen.value) {
      await nextTick()
      if (filterBox.value && filterBox.value.clientHeight > 0) filterViewportH.value = filterBox.value.clientHeight
      const gen = filterGen
      const { visStart, visEnd } = getFilterVisibleRange()
      const ok = await fetchFilterBufferFor(visStart, visEnd, gen)
      if (ok && gen === filterGen) syncFilterDomSlice(true)
      scrollFilterToMatchIndex(idx)
    }

    await jumpToLine(res.matches[idx], opts.focusMain ?? false)
    return true
  } finally {
    filtering.value = false
  }
}

/** 统一搜索栏：上一个 (-1) / 下一个 (+1) 跳转（查询有变先执行搜索，无变直接步进） */
async function stepSearch(dir: 1 | -1, focusMain = false): Promise<void> {
  if (!filePath.value || totalLines.value === 0) return
  const q = query.value.trim()
  if (!q) return
  if (!hasRunQuery.value || lastQuerySig !== currentQuerySig()) {
    await executeSearch({ jumpDir: dir, focusMain })
    return
  }
  const total = filterMatches.value.length
  if (total === 0) {
    ElMessage.info(t('logViewer.noMatches'))
    return
  }
  const base = activeMatchIdx.value >= 0 ? activeMatchIdx.value : dir === 1 ? -1 : 0
  const nextIdx = (base + dir + total) % total
  activeMatchIdx.value = nextIdx
  scrollFilterToMatchIndex(nextIdx)
  await jumpToLine(filterMatches.value[nextIdx], focusMain)
}

function onSearchInputEnter(e: KeyboardEvent): void {
  if (e.isComposing) return
  e.preventDefault()
  void stepSearch(e.shiftKey ? -1 : 1, false)
}

async function toggleMatchList(): Promise<void> {
  if (!query.value.trim()) return
  if (!hasRunQuery.value || lastQuerySig !== currentQuerySig()) {
    await executeSearch({ openList: true, jumpDir: 1, focusMain: false })
    return
  }
  filterOpen.value = !filterOpen.value
  if (filterOpen.value && filterMatches.value.length > 0) {
    await nextTick()
    if (filterBox.value && filterBox.value.clientHeight > 0) filterViewportH.value = filterBox.value.clientHeight
    const gen = filterGen
    const { visStart, visEnd } = getFilterVisibleRange()
    const ok = await fetchFilterBufferFor(visStart, visEnd, gen)
    if (ok && gen === filterGen) syncFilterDomSlice(true)
    if (activeMatchIdx.value >= 0) scrollFilterToMatchIndex(activeMatchIdx.value)
  }
}

function onFilterRowClick(item: LogLineItem): void {
  const idx = filterMatches.value.indexOf(item.lineNo)
  if (idx >= 0) activeMatchIdx.value = idx
  void jumpToLine(item.lineNo, true)
}

async function exportFiltered(includeLineNumbers = false): Promise<void> {
  if (!filterMatches.value.length) return
  const res = await call<{ ok: boolean; path?: string; error?: string }>('export', {
    lineNos: filterMatches.value,
    includeLineNumbers,
    prefix: 'filtered-log'
  })
  if (res.ok && res.path) ElMessage.success(t('logViewer.exported', { path: res.path }))
  else if (res.error) ElMessage.warning(res.error)
}

function applyHistoryQuery(q: string): void {
  query.value = q
  void executeSearch({ jumpDir: 1, focusMain: false })
}

function clearHistory(): void {
  queryHistory.value = []
  persistPrefs()
}

// ---------- 上下分屏拖拽调高 ----------
let splitDragging = false
let splitStartY = 0
let splitStartH = 230

function onSplitterDown(e: PointerEvent): void {
  if (e.button !== 0) return
  splitDragging = true
  splitStartY = e.clientY
  splitStartH = filterPaneHeight.value
  const doc = ownerDocument.value
  doc.addEventListener('pointermove', onSplitterMove, true)
  doc.addEventListener('pointerup', onSplitterUp, true)
  doc.addEventListener('pointercancel', onSplitterUp, true)
}

function onSplitterMove(e: PointerEvent): void {
  if (!splitDragging) return
  const dy = splitStartY - e.clientY
  const maxH = Math.max(180, (rootRef.value?.clientHeight ?? 680) - 240)
  filterPaneHeight.value = Math.max(110, Math.min(maxH, splitStartH + dy))
}

function onSplitterUp(): void {
  if (!splitDragging) return
  splitDragging = false
  const doc = ownerDocument.value
  doc.removeEventListener('pointermove', onSplitterMove, true)
  doc.removeEventListener('pointerup', onSplitterUp, true)
  doc.removeEventListener('pointercancel', onSplitterUp, true)
}

// ---------- 右键上下文菜单（Notepad++ 多样式高亮 + 过滤/书签/复制） ----------
const ctxMenu = reactive({
  visible: false,
  x: 0,
  y: 0,
  token: '',
  lineNo: 0,
  lineText: '',
  ts: null as number | null
})
const fullLineDlg = reactive({ visible: false, lineNo: 0, text: '' })

function closeContextMenu(): void {
  ctxMenu.visible = false
}

function getTokenAtRightClick(item: LogLineItem, e: MouseEvent): string {
  const doc = ownerDocument.value
  const sel = doc.getSelection()?.toString().trim() ?? ''
  if (sel && !sel.includes('\n')) return sel.slice(0, 120)

  // 未显式选中文本时，通过光标坐标回推所在词元
  const anyDoc = doc as Document & {
    caretPositionFromPoint?: (x: number, y: number) => { offsetNode: Node; offset: number } | null
    caretRangeFromPoint?: (x: number, y: number) => Range | null
  }
  let textNode: Node | null = null
  let offset = -1
  if (typeof anyDoc.caretRangeFromPoint === 'function') {
    const range = anyDoc.caretRangeFromPoint(e.clientX, e.clientY)
    if (range) {
      textNode = range.startContainer
      offset = range.startOffset
    }
  } else if (typeof anyDoc.caretPositionFromPoint === 'function') {
    const pos = anyDoc.caretPositionFromPoint(e.clientX, e.clientY)
    if (pos) {
      textNode = pos.offsetNode
      offset = pos.offset
    }
  }
  if (textNode && textNode.nodeType === Node.TEXT_NODE && offset >= 0) {
    const nodeText = textNode.textContent ?? ''
    const word = extractWordAtOffset(nodeText, offset)
    if (word) return word.slice(0, 120)
  }
  return ''
}

function openContextMenu(item: LogLineItem, e: MouseEvent): void {
  activeLine.value = item.lineNo
  ctxMenu.token = getTokenAtRightClick(item, e)
  ctxMenu.lineNo = item.lineNo
  ctxMenu.lineText = item.text
  ctxMenu.ts = extractTimestampMs(item.text)
  const menuW = 248
  const menuH = 340
  const vw = ownerDocument.value.documentElement.clientWidth || 1200
  const vh = ownerDocument.value.documentElement.clientHeight || 800
  ctxMenu.x = Math.max(8, Math.min(e.clientX, vw - menuW - 8))
  ctxMenu.y = Math.max(8, Math.min(e.clientY, vh - menuH - 8))
  ctxMenu.visible = true
}

function quoteForQuery(tok: string): string {
  return /\s/.test(tok) ? `"${tok}"` : tok
}

function ctxApplyStyle(slot: StyleSlotId): void {
  if (ctxMenu.token) setTokenStyle(ctxMenu.token, slot)
  closeContextMenu()
}

function ctxSearchToken(): void {
  if (!ctxMenu.token) return
  query.value = ctxMenu.token
  isRegex.value = false
  invertMatch.value = false
  closeContextMenu()
  void executeSearch({ jumpDir: 1, focusMain: false })
}

function ctxSetFilter(): void {
  if (!ctxMenu.token) return
  query.value = quoteForQuery(ctxMenu.token)
  isRegex.value = false
  invertMatch.value = false
  closeContextMenu()
  void executeSearch({ openList: true, jumpDir: 1, focusMain: false })
}

function ctxAppendOr(): void {
  if (!ctxMenu.token) return
  const piece = quoteForQuery(ctxMenu.token)
  const prev = query.value.trim()
  query.value = prev ? `${prev} OR ${piece}` : piece
  isRegex.value = false
  closeContextMenu()
  void executeSearch({ openList: true, jumpDir: 1, focusMain: false })
}

function ctxExcludeToken(): void {
  if (!ctxMenu.token) return
  const piece = `-${quoteForQuery(ctxMenu.token)}`
  const prev = query.value.trim()
  query.value = prev ? `${prev} ${piece}` : piece
  isRegex.value = false
  closeContextMenu()
  void executeSearch({ openList: true, jumpDir: 1, focusMain: false })
}

function ctxPinA(): void {
  if (ctxMenu.ts !== null) {
    pinA.value = { lineNo: ctxMenu.lineNo, ts: ctxMenu.ts }
    pinB.value = null
  }
  closeContextMenu()
}

function ctxCalcDelta(): void {
  if (ctxMenu.ts !== null && pinA.value) {
    pinB.value = { lineNo: ctxMenu.lineNo, ts: ctxMenu.ts }
  }
  closeContextMenu()
}

function ctxCopyText(text: string): void {
  closeContextMenu()
  if (!text) return
  void window.api.win.writeClipboard(text).then(() => ElMessage.success(t('logViewer.copied')))
}

function ctxInspectFullLine(): void {
  fullLineDlg.lineNo = ctxMenu.lineNo
  fullLineDlg.text = ctxMenu.lineText
  fullLineDlg.visible = true
  closeContextMenu()
}

// ---------- 全局快捷键（Ctrl+F / F3 / Shift+F3 / F2 / Ctrl+F2 / Esc） ----------
function focusUnifiedSearch(): void {
  const sel = ownerDocument.value.getSelection()?.toString().trim() ?? ''
  if (sel && !sel.includes('\n') && sel.length <= 120) {
    query.value = sel
  }
  searchInputRef.value?.focus?.()
  searchInputRef.value?.select?.()
}

function onPanelKeydown(e: KeyboardEvent): void {
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'f') {
    e.preventDefault()
    focusUnifiedSearch()
    return
  }
  if (e.key === 'F3') {
    e.preventDefault()
    void stepSearch(e.shiftKey ? -1 : 1, false)
    return
  }
  if (e.key === 'F2') {
    e.preventDefault()
    if (e.ctrlKey || e.metaKey) {
      if (activeLine.value > 0) toggleBookmark(activeLine.value)
    } else {
      jumpBookmark(e.shiftKey ? -1 : 1)
    }
    return
  }
  if (e.key === 'Escape' && ctxMenu.visible) {
    closeContextMenu()
  }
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
    detectedEnc.value = (res.encoding || '').toUpperCase()
    pinA.value = null
    pinB.value = null
    bookmarks.value = new Set()
    filterMatches.value = []
    hasRunQuery.value = false
    activeMatchIdx.value = -1
    lastQuerySig = ''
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

// ---------- Tauri 原生文件拖放 + HTML5 兜底 ----------
useNativeFileDrop(rootRef, {
  onOver: (over) => {
    dropOver.value = over
  },
  onDrop: async (paths) => {
    if (paths[0]) await openPath(paths[0])
  }
})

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

// ---------- 生命周期与 tail 追加监听 ----------
let offEvent: (() => void) | null = null
let resizeObs: ResizeObserver | null = null

function onGlobalPointerDown(e: PointerEvent): void {
  if (!ctxMenu.visible) return
  const target = e.target as Element | null
  if (!target?.closest('.logv-ctx-menu')) closeContextMenu()
}

onMounted(() => {
  void loadRecent()
  void loadPrefs()
  ownerDocument.value.addEventListener('pointerdown', onGlobalPointerDown, true)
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
  offEvent = window.api.on('logviewer', props.panelId, 'appended', (data) => {
    const info = data as { totalLines: number; size: number; truncated?: boolean }
    const prevLines = totalLines.value
    const wasNearBottom = mainMetrics.value.maxVirtualTop - curMainVirtualTop <= rowH.value * 4
    totalLines.value = info.totalLines
    fileSize.value = info.size
    const truncated = info.truncated === true || info.totalLines < prevLines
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
  onSplitterUp()
  ownerDocument.value.removeEventListener('pointerdown', onGlobalPointerDown, true)
  offEvent?.()
  resizeObs?.disconnect()
  if (flashTimer) clearTimeout(flashTimer)
  void window.api.invoke('logviewer', 'dispose', props.panelId).catch(() => {})
})
</script>

<template>
  <div
    ref="rootRef"
    class="panel logv-root"
    :class="{ 'drop-over': dropOver }"
    @dragover="onDragOver"
    @dragleave="dropOver = false"
    @drop="onDrop"
    @keydown="onPanelKeydown"
  >
    <!-- 顶栏：打开 / 最近日志 / 编码 / Tail / 高亮规则 / 书签 / 字号 / 跳行 -->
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
              <span class="rec-tag" :class="r.source || 'file'">{{ (r.source || 'file').toUpperCase() }}</span>
              <span class="rec-name mono">{{ r.name }}</span>
              <span class="rec-size">{{ fmtSize(r.size) }}</span>
            </el-dropdown-item>
          </el-dropdown-menu>
        </template>
      </el-dropdown>

      <el-select v-model="enc" size="small" style="width: 112px">
        <el-option v-for="e in ENCODINGS" :key="e.value" :value="e.value" :label="e.label" />
      </el-select>

      <el-button size="small" text :icon="Refresh" :disabled="!filePath" :title="t('logViewer.reload')" @click="openPath(filePath)" />
      <el-checkbox v-model="tailLive" size="small" :disabled="!filePath">{{ t('logViewer.tailFollow') }}</el-checkbox>

      <el-popover placement="bottom-start" :width="340" trigger="click">
        <template #reference>
          <el-button size="small" text :icon="MagicStick">{{ t('logViewer.highlights') }}</el-button>
        </template>
        <div class="hl-pop">
          <div v-for="r in rules" :key="r.id" class="hl-item">
            <el-checkbox v-model="r.enabled" size="small" @change="persistPrefs" />
            <span class="hl-swatch" :style="{ background: r.color }" />
            <span class="hl-pat mono" :title="r.pattern">{{ r.pattern }}</span>
            <span v-if="r.isRegex" class="hl-re-tag">.*</span>
            <el-button size="small" text type="danger" @click="removeRule(r.id)">✕</el-button>
          </div>
          <div class="hl-add">
            <input v-model="newRuleColor" type="color" class="hl-color-pick" />
            <el-input v-model="newRulePattern" size="small" :placeholder="t('logViewer.addHighlightPlaceholder')" @keydown.enter="addRule" />
            <el-checkbox v-model="newRuleRegex" size="small">.*</el-checkbox>
            <el-button size="small" type="primary" @click="addRule">+</el-button>
          </div>
        </div>
      </el-popover>

      <!-- 书签快捷菜单 -->
      <el-dropdown trigger="click" :disabled="!filePath">
        <el-button size="small" text :disabled="!filePath">
          <el-icon style="margin-inline-end: 3px; color: #e3b341">
            <StarFilled v-if="bookmarks.size > 0" />
            <Star v-else />
          </el-icon>
          {{ t('logViewer.bookmarks', { count: bookmarks.size }) }}
        </el-button>
        <template #dropdown>
          <el-dropdown-menu>
            <el-dropdown-item :disabled="bookmarks.size === 0" @click="jumpBookmark(1)">{{ t('logViewer.bookmarkNext') }}</el-dropdown-item>
            <el-dropdown-item :disabled="bookmarks.size === 0" @click="jumpBookmark(-1)">{{ t('logViewer.bookmarkPrev') }}</el-dropdown-item>
            <el-dropdown-item divided :disabled="bookmarks.size === 0" @click="exportBookmarks(true)">{{ t('logViewer.bookmarkExport') }}</el-dropdown-item>
            <el-dropdown-item :disabled="bookmarks.size === 0" @click="clearBookmarks">{{ t('logViewer.bookmarkClear') }}</el-dropdown-item>
          </el-dropdown-menu>
        </template>
      </el-dropdown>

      <span class="tb-spacer" />

      <!-- 字号缩放 -->
      <span class="font-ctrl">
        <el-button size="small" text :title="t('logViewer.fontSmaller')" @click="adjustFontSize(-1)">A-</el-button>
        <el-button size="small" text :title="t('logViewer.fontLarger')" @click="adjustFontSize(1)">A+</el-button>
      </span>

      <el-input
        v-model="gotoInput"
        size="small"
        class="mono"
        style="width: 105px"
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

    <!-- Notepad++ 风格激活样式胶囊条（点击胶囊跳转下一处，点 × 移除） -->
    <div v-if="styleMarks.length > 0" class="style-bar">
      <span class="style-bar-lbl">{{ t('logViewer.styleMarks') }}:</span>
      <span
        v-for="m in styleMarks"
        :key="m.text"
        class="style-chip mono"
        :title="t('logViewer.styleJumpTip', { token: m.text })"
        :style="{
          color: styleSlotOf(m.slot).color,
          backgroundColor: styleSlotOf(m.slot).bg,
          borderColor: styleSlotOf(m.slot).border
        }"
        @click="jumpToNextToken(m.text)"
      >
        <span class="chip-dot" :style="{ background: styleSlotOf(m.slot).color }" />
        <span class="chip-txt">{{ m.text }}</span>
        <button class="chip-del" type="button" @click.stop="removeTokenStyle(m.text)">×</button>
      </span>
      <el-button size="small" text type="danger" @click="clearAllTokenStyles">
        {{ t('logViewer.clearAllStyles') }}
      </el-button>
    </div>

    <!-- 上窗格：全量日志虚拟滚动区 -->
    <div
      ref="mainBox"
      class="logv-scroller main-pane mono"
      :style="{ fontSize: `${fontSize}px`, lineHeight: `${rowH}px` }"
      tabindex="0"
      @scroll.passive="onMainScroll"
      @wheel="onMainWheel"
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
            :style="{ ...rowTintStyle(item.text), height: `${rowH}px` }"
            :class="{
              active: activeLine === item.lineNo,
              flash: flashLine === item.lineNo,
              pinned: pinA?.lineNo === item.lineNo || pinB?.lineNo === item.lineNo,
              bookmarked: bookmarks.has(item.lineNo)
            }"
            @click="onSelectMainLine(item, $event)"
            @contextmenu.prevent="openContextMenu(item, $event)"
          >
            <span
              class="l-no"
              :title="t('logViewer.bookmarkToggle')"
              @click.stop="toggleBookmark(item.lineNo)"
            >
              <span v-if="bookmarks.has(item.lineNo)" class="bm-star">★</span>{{ item.lineNo }}
            </span>
            <span class="l-txt">
              <template v-for="(seg, si) in renderSegments(item, activeLine === item.lineNo)" :key="si">
                <span v-if="seg.className" :class="seg.className" :style="seg.style">{{ seg.text }}</span>
                <template v-else>{{ seg.text }}</template>
              </template>
            </span>
          </div>
        </div>
      </div>
    </div>

    <!-- 统一搜索 / 过滤单栏（Ctrl+F 聚焦；支持上下跳转 + 按需展开下方命中列表） -->
    <div class="filter-bar">
      <el-dropdown trigger="click" :disabled="queryHistory.length === 0">
        <el-button size="small" text :icon="Clock" :title="t('logViewer.historyTitle')" :disabled="queryHistory.length === 0" />
        <template #dropdown>
          <el-dropdown-menu class="history-menu">
            <el-dropdown-item v-if="queryHistory.length === 0" disabled>{{ t('logViewer.noHistory') }}</el-dropdown-item>
            <el-dropdown-item v-for="hq in queryHistory" :key="hq" class="mono" @click="applyHistoryQuery(hq)">
              {{ hq }}
            </el-dropdown-item>
            <el-dropdown-item v-if="queryHistory.length > 0" divided @click="clearHistory">
              {{ t('logViewer.clearHistory') }}
            </el-dropdown-item>
          </el-dropdown-menu>
        </template>
      </el-dropdown>

      <el-input
        ref="searchInputRef"
        v-model="query"
        size="small"
        class="filter-input mono"
        clearable
        :placeholder="t('logViewer.searchPlaceholder')"
        @keydown.enter="onSearchInputEnter"
        @keydown.esc="mainBox?.focus()"
      />

      <!-- 紧凑选项开关 -->
      <div class="opt-pills">
        <button
          type="button"
          class="opt-pill mono"
          :class="{ on: isRegex }"
          :title="t('logViewer.regex')"
          @click="isRegex = !isRegex"
        >.*</button>
        <button
          type="button"
          class="opt-pill mono"
          :class="{ on: caseSensitive }"
          :title="t('logViewer.caseSensitive')"
          @click="caseSensitive = !caseSensitive"
        >Aa</button>
        <button
          type="button"
          class="opt-pill mono"
          :class="{ on: wholeWord }"
          :title="t('logViewer.wholeWord')"
          @click="wholeWord = !wholeWord"
        >\b</button>
        <button
          type="button"
          class="opt-pill mono"
          :class="{ on: invertMatch }"
          :title="t('logViewer.invert')"
          @click="invertMatch = !invertMatch"
        >!</button>
      </div>

      <!-- 上一个 / 下一个快捷导航 -->
      <el-button-group size="small">
        <el-button
          :icon="ArrowUp"
          :disabled="!filePath || !query.trim()"
          :title="t('logViewer.prevMatch')"
          @click="stepSearch(-1, false)"
        />
        <el-button
          :icon="ArrowDown"
          :loading="filtering"
          :disabled="!filePath || !query.trim()"
          :title="t('logViewer.nextMatch')"
          @click="stepSearch(1, false)"
        />
      </el-button-group>

      <!-- 命中计数 -->
      <span v-if="hasRunQuery" class="filter-stat mono">
        <template v-if="filterMatches.length > 0">
          {{ t('logViewer.matchIndexStat', { cur: activeMatchIdx >= 0 ? activeMatchIdx + 1 : 0, count: filterMatches.length, ms: filterElapsedMs }) }}
        </template>
        <template v-else>{{ t('logViewer.noMatches') }}</template>
        <template v-if="filterTruncated"> ({{ t('logViewer.truncated') }})</template>
      </span>

      <!-- 展开 / 收起下方命中列表 -->
      <el-button
        size="small"
        :type="filterOpen ? 'primary' : 'default'"
        :plain="!filterOpen"
        :icon="List"
        :disabled="!filePath || !query.trim()"
        @click="toggleMatchList"
      >
        {{ t('logViewer.matchListBtn', { count: hasRunQuery ? filterMatches.length : 0 }) }}
      </el-button>

      <!-- 导出命中行 -->
      <el-dropdown v-if="hasRunQuery && filterMatches.length > 0" trigger="click">
        <el-button size="small" text :icon="Download">{{ t('logViewer.exportFiltered') }} ▾</el-button>
        <template #dropdown>
          <el-dropdown-menu>
            <el-dropdown-item @click="exportFiltered(false)">{{ t('logViewer.exportPlain') }}</el-dropdown-item>
            <el-dropdown-item @click="exportFiltered(true)">{{ t('logViewer.exportWithLineNo') }}</el-dropdown-item>
          </el-dropdown-menu>
        </template>
      </el-dropdown>
    </div>

    <!-- 可拖拽上下分屏分隔条 -->
    <div v-if="filterOpen" class="pane-splitter" @pointerdown="onSplitterDown" />

    <!-- 下窗格：Klogg 过滤命中列表 -->
    <div
      v-if="filterOpen"
      ref="filterBox"
      class="logv-scroller filter-pane mono"
      :style="{ height: `${filterPaneHeight}px`, fontSize: `${fontSize}px`, lineHeight: `${rowH}px` }"
      @scroll.passive="onFilterScroll"
    >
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
            :style="{ ...rowTintStyle(item.text), height: `${rowH}px` }"
            :class="{
              active: activeLine === item.lineNo,
              bookmarked: bookmarks.has(item.lineNo)
            }"
            @click="onFilterRowClick(item)"
            @contextmenu.prevent="openContextMenu(item, $event)"
          >
            <span
              class="l-no"
              :title="t('logViewer.bookmarkToggle')"
              @click.stop="toggleBookmark(item.lineNo)"
            >
              <span v-if="bookmarks.has(item.lineNo)" class="bm-star">★</span>{{ item.lineNo }}
            </span>
            <span class="l-txt">
              <template v-for="(seg, si) in renderSegments(item, activeLine === item.lineNo)" :key="si">
                <span v-if="seg.className" :class="seg.className" :style="seg.style">{{ seg.text }}</span>
                <template v-else>{{ seg.text }}</template>
              </template>
            </span>
          </div>
        </div>
      </div>
    </div>

    <!-- 底部状态栏 -->
    <div class="logv-status mono">
      <span class="st-group">
        <span>{{ t('logViewer.totalLines', { count: totalLines.toLocaleString() }) }}</span>
        <span class="sep">|</span>
        <span>{{ fmtSize(fileSize) }}</span>
        <template v-if="detectedEnc">
          <span class="sep">|</span>
          <span>{{ t('logViewer.detectedEnc', { enc: detectedEnc }) }}</span>
        </template>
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

    <!-- 原生拖放视觉提示遮罩 -->
    <div v-if="dropOver" class="drop-overlay">
      <div class="drop-overlay-card">
        <el-icon :size="28"><FolderOpened /></el-icon>
        <span>{{ t('logViewer.dropHint') }}</span>
      </div>
    </div>

    <!-- Notepad++ 风格右键上下文菜单 -->
    <div
      v-if="ctxMenu.visible"
      class="logv-ctx-menu"
      :style="{ left: `${ctxMenu.x}px`, top: `${ctxMenu.y}px` }"
      @contextmenu.prevent
    >
      <template v-if="ctxMenu.token">
        <div class="ctx-token-head mono" :title="ctxMenu.token">“{{ ctxMenu.token }}”</div>
        <div class="ctx-style-row">
          <button
            v-for="slot in LOG_STYLE_SLOTS"
            :key="slot.id"
            type="button"
            class="ctx-style-btn"
            :class="{ active: findTokenStyleSlot(ctxMenu.token) === slot.id }"
            :title="t('logViewer.styleSlot', { n: slot.id })"
            :style="{
              color: slot.color,
              backgroundColor: slot.bg,
              borderColor: slot.border
            }"
            @click="ctxApplyStyle(slot.id)"
          >
            {{ slot.id }}
          </button>
        </div>
        <button
          v-if="findTokenStyleSlot(ctxMenu.token) !== null"
          type="button"
          class="ctx-item"
          @click="removeTokenStyle(ctxMenu.token); closeContextMenu()"
        >
          {{ t('logViewer.clearTokenStyle', { token: ctxMenu.token.slice(0, 18) }) }}
        </button>
        <div class="ctx-sep" />
        <button type="button" class="ctx-item" @click="ctxSearchToken">
          <el-icon><Search /></el-icon><span>{{ t('logViewer.ctxSearchToken') }}</span>
        </button>
        <button type="button" class="ctx-item" @click="ctxSetFilter">
          <el-icon><List /></el-icon><span>{{ t('logViewer.ctxSetFilter') }}</span>
        </button>
        <button type="button" class="ctx-item" @click="ctxAppendOr">
          <span>+</span><span>{{ t('logViewer.ctxAppendOr') }}</span>
        </button>
        <button type="button" class="ctx-item" @click="ctxExcludeToken">
          <span>−</span><span>{{ t('logViewer.ctxExcludeToken') }}</span>
        </button>
        <div class="ctx-sep" />
      </template>

      <button v-if="styleMarks.length > 0" type="button" class="ctx-item danger" @click="clearAllTokenStyles(); closeContextMenu()">
        {{ t('logViewer.clearAllStyles') }}
      </button>

      <button type="button" class="ctx-item" @click="toggleBookmark(ctxMenu.lineNo); closeContextMenu()">
        <el-icon><Star /></el-icon><span>{{ t('logViewer.bookmarkToggle') }}</span>
      </button>
      <button v-if="ctxMenu.ts !== null" type="button" class="ctx-item" @click="ctxPinA">
        <el-icon><Timer /></el-icon><span>{{ t('logViewer.ctxPinA') }}</span>
      </button>
      <button v-if="ctxMenu.ts !== null && pinA" type="button" class="ctx-item" @click="ctxCalcDelta">
        <el-icon><Timer /></el-icon><span>{{ t('logViewer.ctxCalcDelta', { line: pinA.lineNo }) }}</span>
      </button>
      <div class="ctx-sep" />
      <button v-if="ctxMenu.token" type="button" class="ctx-item" @click="ctxCopyText(ctxMenu.token)">
        <el-icon><CopyDocument /></el-icon><span>{{ t('logViewer.ctxCopySelection') }}</span>
      </button>
      <button type="button" class="ctx-item" @click="ctxCopyText(ctxMenu.lineText)">
        <el-icon><CopyDocument /></el-icon><span>{{ t('logViewer.ctxCopyLine') }}</span>
      </button>
      <button type="button" class="ctx-item" @click="ctxInspectFullLine">
        <span>{{ t('logViewer.ctxViewFullLine') }}</span>
      </button>
    </div>

    <!-- 超长行完整内容查看弹窗 -->
    <el-dialog v-model="fullLineDlg.visible" :title="t('logViewer.lineDetailTitle', { line: fullLineDlg.lineNo })" width="700px" append-to-body>
      <pre class="full-line-pre mono">{{ fullLineDlg.text }}</pre>
      <template #footer>
        <el-button size="small" :icon="CopyDocument" @click="ctxCopyText(fullLineDlg.text)">{{ t('logViewer.ctxCopyLine') }}</el-button>
        <el-button size="small" type="primary" @click="fullLineDlg.visible = false">OK</el-button>
      </template>
    </el-dialog>
  </div>
</template>

<style scoped>
.logv-root {
  position: relative;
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
.font-ctrl {
  display: inline-flex;
  align-items: center;
  gap: 0;
}
.font-ctrl :deep(.el-button) {
  padding-inline: 5px;
  margin: 0;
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
.style-bar {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 6px;
  padding: 4px 10px;
  background: var(--el-fill-color-extra-light);
  border-block-end: 1px solid var(--el-border-color-lighter);
  flex-shrink: 0;
}
.style-bar-lbl {
  font-size: 11px;
  color: var(--el-text-color-secondary);
}
.style-chip {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  padding: 1px 6px;
  border-radius: 4px;
  border: 1px solid transparent;
  font-size: 11px;
  cursor: pointer;
  max-width: 200px;
}
.chip-dot {
  inline-size: 7px;
  block-size: 7px;
  border-radius: 50%;
  flex-shrink: 0;
}
.chip-txt {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.chip-del {
  background: none;
  border: none;
  color: inherit;
  cursor: pointer;
  padding: 0 2px;
  font-size: 13px;
  line-height: 1;
  opacity: 0.75;
}
.chip-del:hover {
  opacity: 1;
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
  color: var(--el-text-color-regular);
  outline: none;
}
.main-pane {
  flex: 1 1 0;
  min-block-size: 140px;
}
.pane-splitter {
  flex: 0 0 5px;
  cursor: row-resize;
  background: var(--el-border-color-lighter);
  transition: background 0.15s ease;
}
.pane-splitter:hover {
  background: var(--el-color-primary);
}
.filter-pane {
  flex: 0 0 auto;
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
  grid-template-columns: 76px minmax(0, 1fr);
  align-items: center;
  cursor: text;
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
.lrow.bookmarked .l-no {
  color: #38bdf8;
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
  cursor: pointer;
}
.bm-star {
  color: #facc15;
  margin-inline-end: 3px;
}
.l-txt {
  padding-inline: 8px;
  white-space: pre;
}
.hl-search {
  background: rgba(250, 204, 21, 0.34);
  color: #fef08a;
  border-radius: 2px;
  padding: 0 1px;
}
.hl-search-active {
  background: #f59e0b;
  color: #0d1117;
  font-weight: 700;
  border-radius: 2px;
  padding: 0 2px;
}
.hl-token {
  border-radius: 3px;
  padding: 0 2px;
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
  gap: 6px;
  padding: 5px 8px;
  background: var(--el-fill-color-lighter);
  border-block: 1px solid var(--el-border-color-lighter);
  flex-shrink: 0;
  flex-wrap: wrap;
}
.filter-input {
  flex: 1 1 240px;
  min-inline-size: 160px;
}
.opt-pills {
  display: inline-flex;
  align-items: center;
  gap: 3px;
}
.opt-pill {
  height: 24px;
  min-width: 26px;
  padding: 0 5px;
  border-radius: 4px;
  border: 1px solid var(--el-border-color);
  background: var(--el-bg-color);
  color: var(--el-text-color-secondary);
  font-size: 11px;
  cursor: pointer;
  transition: all 0.12s ease;
}
.opt-pill:hover {
  border-color: var(--el-color-primary-light-5);
  color: var(--el-text-color-primary);
}
.opt-pill.on {
  background: var(--el-color-primary);
  border-color: var(--el-color-primary);
  color: #fff;
  font-weight: 700;
}
.filter-stat {
  font-size: 11px;
  color: var(--el-color-primary);
  white-space: nowrap;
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
.rec-tag.file {
  background: rgba(210, 168, 255, 0.2);
  color: #d2a8ff;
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
.hl-re-tag {
  font-size: 10px;
  padding: 0 4px;
  border-radius: 3px;
  background: var(--el-fill-color);
  color: var(--el-text-color-secondary);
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
.drop-overlay {
  position: absolute;
  inset: 0;
  z-index: 50;
  display: flex;
  align-items: center;
  justify-content: center;
  background: rgba(13, 17, 23, 0.72);
  border: 2px dashed var(--el-color-primary);
  pointer-events: none;
}
.drop-overlay-card {
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 8px;
  padding: 20px 32px;
  border-radius: 10px;
  background: var(--el-bg-color-overlay);
  color: var(--el-color-primary);
  font-size: 14px;
  font-weight: 600;
  box-shadow: var(--el-box-shadow);
}
.logv-ctx-menu {
  position: fixed;
  z-index: 9999;
  min-width: 220px;
  max-width: 280px;
  padding: 5px;
  border-radius: 8px;
  background: var(--el-bg-color-overlay);
  border: 1px solid var(--el-border-color);
  box-shadow: var(--el-box-shadow-light);
  display: flex;
  flex-direction: column;
  gap: 2px;
}
.ctx-token-head {
  padding: 3px 8px 4px;
  font-size: 11px;
  color: var(--el-text-color-secondary);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.ctx-style-row {
  display: flex;
  align-items: center;
  gap: 5px;
  padding: 2px 8px 5px;
}
.ctx-style-btn {
  flex: 1;
  height: 24px;
  border-radius: 4px;
  border: 1px solid transparent;
  font-size: 11px;
  font-weight: 700;
  cursor: pointer;
  transition: transform 0.1s ease;
}
.ctx-style-btn:hover {
  transform: scale(1.06);
}
.ctx-style-btn.active {
  outline: 2px solid #fff;
}
.ctx-item {
  display: flex;
  align-items: center;
  gap: 7px;
  width: 100%;
  padding: 5px 8px;
  border: none;
  border-radius: 5px;
  background: transparent;
  color: var(--el-text-color-regular);
  font-size: 12px;
  text-align: left;
  cursor: pointer;
}
.ctx-item:hover {
  background: var(--el-fill-color);
  color: var(--el-text-color-primary);
}
.ctx-item.danger {
  color: var(--el-color-danger);
}
.ctx-sep {
  height: 1px;
  margin: 3px 4px;
  background: var(--el-border-color-lighter);
}
.full-line-pre {
  margin: 0;
  padding: 10px;
  max-height: 420px;
  overflow: auto;
  white-space: pre-wrap;
  word-break: break-all;
  font-size: 12px;
  line-height: 1.5;
  border-radius: 6px;
  background: var(--el-fill-color-darker);
  color: var(--el-text-color-primary);
}
</style>

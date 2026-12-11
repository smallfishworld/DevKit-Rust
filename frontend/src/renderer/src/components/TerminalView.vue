<script setup lang="ts">
/**
 * 共享终端组件（xterm.js 封装）
 * 串口助手 / SSH 终端共用：ANSI 彩色、VT100 仿真、键盘直入、字体字号与缩放
 * 复制粘贴：选中后左键点击复制；终端内右键直接粘贴
 * 搜索：Ctrl+F 打开搜索条，Enter/下一个按钮向下找，Shift+Enter 向上找
 * 数据流：父组件调 write()/info() 灌入远端输出；@data 把键入原样交给父组件发送
 */
import { onMounted, onUnmounted, ref, watch } from 'vue'
import { Terminal } from '@xterm/xterm'
import { FitAddon } from '@xterm/addon-fit'
import { SearchAddon } from '@xterm/addon-search'
import { WebglAddon } from '@xterm/addon-webgl'
import TerminalHistoryInline from './TerminalHistoryInline.vue'
import { LiveSearchRefresh, refreshSearchHighlights } from './termSearch'
import '@xterm/xterm/css/xterm.css'
import { resolveGlobalKey, resolveMouseDown, resolveTermKey, localEchoFor } from './termInput'
import { fmtStamp, stampLines } from '../../../shared/logtext'
import { VtGuard, reopenResetSequence, type VtGuardStats } from '../../../shared/vtguard'
import { useAppearanceStore } from '@renderer/stores/appearance'
import { toXtermTheme } from '@renderer/theme'
import { usePanelDocument } from '../composables/usePanelWindow'
import { paneResizing } from '../composables/useSidebarDrag'
import { useI18n } from 'vue-i18n'

const props = withDefaults(
  defineProps<{
    /** 字体族（首个为有效字体，缺省自动回退到 Consolas/等宽） */
    font?: string
    /** 字号，Ctrl+滚轮缩放范围 9~28 */
    fontSize?: number
    /** 本地回显：远端不回显时勾选可看到自己敲入的字符 */
    localEcho?: boolean
    /** 显示时间戳：每批接收数据前插灰色本地时间 [HH:MM:SS.mmm]（与日志落盘格式一致） */
    showTime?: boolean
    /**
     * 回滚保护（默认关，串口面板显式开启）：中和 `CSI 3J`（擦回滚）、`ESC c`（硬复位）、
     * 备用屏切换 —— 这三者会销毁已滚出屏幕的内容，表现为「前半段看不见、滚动也看不见」。
     * SSH/本地终端不开：vim/top 依赖备用屏，`clear` 擦回滚也是远端终端的正常语义。
     */
    guardScrollback?: boolean
    /** When provided, scrolling beyond xterm's oldest row opens disk-backed history. */
    historyPanelId?: string
  }>(),
  {
    font: 'Consolas',
    fontSize: 13,
    localEcho: false,
    showTime: false,
    guardScrollback: false
  }
)

const appearance = useAppearanceStore()
const panelDocument = usePanelDocument()
const { t } = useI18n()

const emit = defineEmits<{
  /** 键盘原始输入（Enter 为 \r），由父组件决定发到哪 */
  (e: 'data', text: string): void
  /** 终端行列变化（SSH 需转发 setWindow，串口可忽略） */
  (e: 'resize', size: { cols: number; rows: number }): void
  /** 缩放/换字号时同步（父组件持久化） */
  (e: 'update:fontSize', size: number): void
  /** 回滚保护命中（每批最多一次，已累计）：父组件用来提示「设备发了清回滚/复位」 */
  (e: 'guard', stats: VtGuardStats): void
  /** 设备切了备用屏（原样放行，仅统计）：父组件用来在日志里留痕，便于事后归因 */
  (e: 'altscreen', count: number): void
}>()

const DEFAULT_FONT_SIZE = 13
const SIZES = [10, 11, 12, 13, 14, 15, 16, 17, 18, 20, 22, 24, 26, 28]

const termBox = ref<HTMLElement | null>(null)
const historyVisible = ref(false)
let historyRequestId = 0
let historyChecking = false
let term: Terminal | null = null
let fitAddon: FitAddon | null = null
let searchAddon: SearchAddon | null = null
let webglAddon: WebglAddon | null = null
let resizeObserver: ResizeObserver | null = null
/** fit 节流的收尾定时器（拖动停止后补最后一次重排） */
let fitFrame: number | null = null
let fitRefreshFrame: number | null = null
let fitTrailingTimer: ReturnType<typeof setTimeout> | null = null
let pendingFitAfterDrag = false
let stopDragWatch: (() => void) | null = null
let webglRecoverFrame: number | null = null
let webglContextLossCount = 0
let webglContextLossWindowStart = 0
let webglDisabledForSession = false
// 被 select/clearSelection 补丁包装前的原始方法（doSearch 需要绕过锁造临时锚点选区）
let rawSelect: ((col: number, row: number, length: number) => void) | null = null

function fontFamilyCss(): string {
  // 末尾追加 CJK 回退：Consolas / Courier New 均无中文字形，
  // WebGL 渲染器遇缺字形会留空（中文输出「不显示」的根因）。
  // 中文字形放在等宽字体之后，拉丁字符仍走 Consolas，CJK 自然双宽对齐。
  return `${props.font}, Consolas, "Courier New", "Microsoft YaHei", "PingFang SC", monospace`
}

/** 重建 WebGL 渲染器：GPU 上下文丢失/窗口隐藏后恢复用 */
function recreateWebgl(): void {
  if (!term || webglDisabledForSession) return
  try {
    const addon = new WebglAddon()
    // GPU 驱动重置或双 WebGL 分屏高频缩放时可能触发 contextLoss：
    // 不可在事件回调里同步重建（WebView2/ANGLE 尚未恢复上下文会导致持续黑屏），
    // 先释放并强制 DOM 渲染器刷新当前视口，再在下一帧异步重建；若短时反复丢失则回退 DOM 渲染。
    addon.onContextLoss(() => {
      if (webglAddon !== addon) return
      webglAddon?.dispose()
      webglAddon = null
      if (term) term.refresh(0, Math.max(0, term.rows - 1))

      const now = Date.now()
      if (now - webglContextLossWindowStart > 15_000) {
        webglContextLossWindowStart = now
        webglContextLossCount = 0
      }
      webglContextLossCount++
      if (webglContextLossCount > 3) {
        webglDisabledForSession = true
        return
      }
      if (webglRecoverFrame !== null) cancelAnimationFrame(webglRecoverFrame)
      webglRecoverFrame = requestAnimationFrame(() => {
        webglRecoverFrame = null
        if (!panelDocument.value.hidden && term && !webglAddon) {
          recreateWebgl()
          if (term) term.refresh(0, Math.max(0, term.rows - 1))
        }
      })
    })
    webglAddon = addon
    term.loadAddon(addon)
  } catch {
    webglAddon = null
  }
}

/** Preserve the parser geometry while a v-show tab has no layout box. */
function fitVisibleTerminal(force = false): void {
  const box = termBox.value
  if (!term || !fitAddon || !box || box.clientWidth <= 0 || box.clientHeight <= 0) return
  const proposed = fitAddon.proposeDimensions()
  if (!proposed || proposed.cols <= 0 || proposed.rows <= 0) return
  if (!force && proposed.cols === term.cols && proposed.rows === term.rows) return
  fitAddon.fit()
  // WebGL 画布尺寸变化会清空帧缓冲；显式触发一次下一帧全视口重绘，彻底杜绝缩放后黑屏
  if (fitRefreshFrame !== null) cancelAnimationFrame(fitRefreshFrame)
  fitRefreshFrame = requestAnimationFrame(() => {
    fitRefreshFrame = null
    if (term) term.refresh(0, Math.max(0, term.rows - 1))
  })
}

/** 窗口最小化/隐藏时 Windows 会丢失 GPU 上下文，回到可见时重建 WebGL 渲染器避免花屏 */
function onVisibilityChange(): void {
  if (panelDocument.value.hidden) {
    webglAddon?.dispose()
    webglAddon = null
  } else if (term) {
    if (!webglAddon) recreateWebgl()
    fitVisibleTerminal()
  }
}

function listenIn(doc: Document): void {
  doc.addEventListener('visibilitychange', onVisibilityChange)
  doc.defaultView?.addEventListener('keydown', onGlobalKeydown, true)
}

function stopListeningIn(doc: Document): void {
  doc.removeEventListener('visibilitychange', onVisibilityChange)
  doc.defaultView?.removeEventListener('keydown', onGlobalKeydown, true)
}

watch(panelDocument, (current, previous) => {
  if (!term || !termBox.value) return
  stopListeningIn(previous)
  listenIn(current)
  webglAddon?.dispose()
  webglAddon = null
  // xterm rebinds its owning window when open() is called after the DOM has moved.
  term.open(termBox.value)
  onVisibilityChange()
}, { flush: 'post' })

onMounted(() => {
  if (!termBox.value || term) return
  term = new Terminal({
    fontFamily: fontFamilyCss(),
    fontSize: props.fontSize,
    lineHeight: 1.2,
    cursorBlink: true,
    convertEol: true, // 兼容只发 \n 的裸设备；\r\n 设备不受影响
    scrollback: 200_000,
    fastScrollSensitivity: 5,
    smoothScrollDuration: 0,
    // addon-search 的结果高亮依赖 registerDecoration（proposed API）
    allowProposedApi: true,
    theme: toXtermTheme(appearance.terminalTheme)
  })
  fitAddon = new FitAddon()
  term.loadAddon(fitAddon)
  searchAddon = new SearchAddon()
  term.loadAddon(searchAddon)
  searchAddon.onDidChangeResults(onSearchResults)
  term.onWriteParsed(() => {
    if (searchOpen.value && searchTerm.value) liveSearchRefresh.request()
  })
  // 查找打开期间用户点击终端后锁定选区操作：SearchAddon 在每次终端写入后会延时
  // findPrevious(incremental) 重新 select 命中项，把用户刚拖出的手动选区顶掉。
  // 锁定期间 addon 的 select/clearSelection 变为空操作（高亮装饰不受影响），
  // 回到查找框触发 doSearch 时解锁，命中导航恢复正常。
  const boundSelect = term.select.bind(term)
  const boundClearSelection = term.clearSelection.bind(term)
  rawSelect = boundSelect
  term.select = (col: number, row: number, length: number): void => {
    if (!selectionLocked) boundSelect(col, row, length)
  }
  term.clearSelection = (): void => {
    if (!selectionLocked) boundClearSelection()
  }
  term.open(termBox.value)
  fitVisibleTerminal()

  // WebGL 渲染器：刷屏日志高吞吐下性能远优于默认 DOM 渲染器
  // （GPU 不可用时 addon 会告警并自动回退 DOM，不影响功能）
  recreateWebgl()
  listenIn(panelDocument.value)
  // 键盘直入：xterm 捕获按键后交给父组件发送
  term.onData((data) => {
    if (props.localEcho) {
      // \x7f/\b 被 VT 解析器当无操作，直接回写屏幕删除会失效（见 localEchoFor）
      writeTerm(localEchoFor(data))
      midLine = !/[\r\n]$/.test(data)
    }
    emit('data', data)
  })
  term.onResize(({ cols, rows }) => emit('resize', { cols, rows }))
  // 容器尺寸变化（含标签页切换 0→有尺寸）时重排：
  // 1) 分屏/侧栏拖拽期间延迟 fit，松手后再一次性重排，避免双终端刷屏时并发 20 万行 reflow + WebGL 画布反复重建导致卡顿或黑屏；
  // 2) 非拖拽（窗口缩放等）采用 150ms 防抖 + 360ms 最大等待间隔。
  const FIT_DEBOUNCE_MS = 150
  const FIT_MAX_WAIT_MS = 360
  let lastFitAt = 0
  const runFit = (): void => {
    if (fitFrame !== null) return
    // Defer layout writes out of the ResizeObserver delivery cycle.
    fitFrame = requestAnimationFrame(() => {
      fitFrame = null
      lastFitAt = Date.now()
      try {
        fitVisibleTerminal()
      } catch {
        /* 容器 0 尺寸时 fit 可能抛错，忽略 */
      }
    })
  }
  resizeObserver = new ResizeObserver(() => {
    if (paneResizing.value) {
      pendingFitAfterDrag = true
      return
    }
    const now = Date.now()
    const since = now - lastFitAt
    if (since >= FIT_MAX_WAIT_MS) {
      if (fitTrailingTimer) {
        clearTimeout(fitTrailingTimer)
        fitTrailingTimer = null
      }
      runFit()
      return
    }
    if (fitTrailingTimer) clearTimeout(fitTrailingTimer)
    fitTrailingTimer = setTimeout(() => {
      fitTrailingTimer = null
      runFit()
    }, FIT_DEBOUNCE_MS)
  })
  resizeObserver.observe(termBox.value)
  stopDragWatch = watch(paneResizing, (resizing) => {
    if (!resizing && pendingFitAfterDrag) {
      pendingFitAfterDrag = false
      if (fitTrailingTimer) {
        clearTimeout(fitTrailingTimer)
        fitTrailingTimer = null
      }
      runFit()
    }
  })
  termBox.value.addEventListener('mousedown', onMousedown, true)
  termBox.value.addEventListener('contextmenu', onContextmenu, true)
  // Ctrl+= / Ctrl+- / Ctrl+0 缩放（拦截，不发给远端）；Ctrl+F 打开搜索
  // Ctrl+C 有选区时复制、无选区时照旧作为中断信号；Ctrl+V 粘贴（判定逻辑见 termInput.ts）
  term.attachCustomKeyEventHandler((ev) => {
    // 查找打开时焦点在终端按 Esc：关闭查找（不拦截会把 \x1b 发给远端）
    if (searchOpen.value && ev.type === 'keydown' && ev.key === 'Escape') {
      closeSearch()
      return false
    }
    const act = resolveTermKey({
      type: ev.type,
      ctrlKey: ev.ctrlKey,
      altKey: ev.altKey,
      metaKey: ev.metaKey,
      key: ev.key,
      hasSelection: !!term?.getSelection()
    })
    switch (act) {
      case 'zoom-in':
        zoom(1)
        return false
      case 'zoom-out':
        zoom(-1)
        return false
      case 'zoom-reset':
        setFontSize(DEFAULT_FONT_SIZE)
        return false
      case 'open-search':
        openSearch()
        return false
      case 'copy':
        // preventDefault：否则浏览器原生复制/粘贴仍会走 xterm textarea 的 paste 监听，导致粘贴两次
        if (term) void window.api.win.writeClipboard(term.getSelection())
        ev.preventDefault()
        return false
      case 'paste':
        pasteFromClipboard()
        ev.preventDefault()
        return false
      default:
        // 其余 Ctrl 组合（Ctrl+Z/D/\ 等）放行给 xterm 作为终端控制键发出
        return true
    }
  })
  // Ctrl+滚轮缩放（须非 passive 才能阻止默认滚动）
  termBox.value.addEventListener('wheel', onWheel, { passive: false })
  termBox.value.addEventListener('wheel', onHistoryWheel, { passive: false, capture: true })
})

onUnmounted(() => {
  liveSearchRefresh.cancel()
  stopListeningIn(panelDocument.value)
  termBox.value?.removeEventListener('wheel', onWheel)
  termBox.value?.removeEventListener('wheel', onHistoryWheel, true)
  termBox.value?.removeEventListener('mousedown', onMousedown, true)
  termBox.value?.removeEventListener('contextmenu', onContextmenu, true)
  if (fitTrailingTimer) {
    clearTimeout(fitTrailingTimer)
    fitTrailingTimer = null
  }
  if (fitFrame !== null) {
    cancelAnimationFrame(fitFrame)
    fitFrame = null
  }
  if (fitRefreshFrame !== null) {
    cancelAnimationFrame(fitRefreshFrame)
    fitRefreshFrame = null
  }
  if (webglRecoverFrame !== null) {
    cancelAnimationFrame(webglRecoverFrame)
    webglRecoverFrame = null
  }
  stopDragWatch?.()
  stopDragWatch = null
  resizeObserver?.disconnect()
  resizeObserver = null
  webglAddon?.dispose()
  webglAddon = null
  // 作废挂起的清屏与在途计数：term 即将释放，write 回调不应再触发清屏/ACK 逻辑
  clearPending = null
  inFlightWrites = 0
  historyRequestId++
  term?.dispose()
  term = null
  fitAddon = null
  searchAddon = null
})

// ---------- 复制粘贴 ----------
// xterm 自身的 mousedown 处理器会立刻清空选区开始新选择；
// 本组件的监听在捕获阶段先于 xterm 执行，才能读到点击前的选区
function onMousedown(e: MouseEvent): void {
  if (!term) return
  const hasSelection = !!term.getSelection()
  const act = resolveMouseDown({
    button: e.button,
    hasSelection
  })
  // 查找打开时点击终端：锁定选区操作，阻止 addon 的延时重选把选区/视口拉回命中处，
  // 用户的手动选区与复制粘贴不受影响；高亮装饰保留。回到查找框触发查找时解锁。
  if (searchOpen.value) {
    selectionLocked = true
  }
  switch (act) {
    case 'copy':
      // 捕获阶段选区尚在（xterm 随后会清空选区开始新选择）
      void window.api.win.writeClipboard(term.getSelection())
      return
    case 'paste':
      pasteFromClipboard()
      return
    default:
      return
  }
}

function onContextmenu(e: MouseEvent): void {
  e.preventDefault()
}

function pasteFromClipboard(): void {
  void window.api.win.readClipboard().then((text) => {
    if (text) emit('data', text)
  })
}

// ---------- 终端控制键（Ctrl+C/Z/D/\ 等） ----------
// xterm 在终端有焦点时已能把 Ctrl+C 发成 \x03；但焦点离开终端后（如点了会话/发送框）
// 这些键会被浏览器默认行为吃掉。这里在捕获阶段兜底：焦点不在输入型元素时，
// 把常用终端控制键作为终端输入发出（判定逻辑见 termInput.ts 的 resolveGlobalKey）。

function isEditableTarget(el: EventTarget | null): boolean {
  if (!(el instanceof HTMLElement)) return false
  const tag = el.tagName
  return tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || el.isContentEditable
}

function onGlobalKeydown(e: KeyboardEvent): void {
  if (!term) return
  const panel = termBox.value?.closest('.tab-page')
  if (!panel || panel.getAttribute('data-slot') === 'hidden') return
  const origin = e.target as Element | null
  if (origin?.closest?.('.el-overlay')) return
  const targetPanel = origin?.closest?.('.tab-page') ??
    panel.parentElement?.querySelector('.tab-page.is-term-target:not([data-slot="hidden"])') ??
    panel.parentElement?.querySelector('.tab-page:not([data-slot="hidden"]):has(.xterm)')
  if (targetPanel !== panel) return
  const act = resolveGlobalKey({
    ctrlKey: e.ctrlKey,
    altKey: e.altKey,
    metaKey: e.metaKey,
    key: e.key,
    editableTarget: isEditableTarget(e.target),
    hasSelection: !!term.getSelection()
  })
  if (act.kind === 'none') return
  // 阻止浏览器默认行为（如 Ctrl+C 复制），并作为终端输入/复制执行
  e.preventDefault()
  e.stopPropagation()
  if (act.kind === 'copy') void window.api.win.writeClipboard(term.getSelection())
  else emit('data', act.seq)
}

/** Native scrolling uses xterm's existing scrollback first, then disk history.
 * This does not inject old logs into the live xterm parser or alter live ACKs.
 */
function onHistoryWheel(e: WheelEvent): void {
  if (!props.historyPanelId || e.ctrlKey || e.deltaY >= 0 || historyVisible.value || !term) return
  if (term.buffer.active.type !== 'normal' || term.buffer.active.viewportY !== 0) return
  e.preventDefault()
  if (historyChecking) return
  historyChecking = true
  const requestId = ++historyRequestId
  const truncated = term.buffer.active.length >= term.rows + (term.options.scrollback ?? 200_000)
  void window.api.invoke('serial', 'history:available', props.historyPanelId, { truncated })
    .then(available => {
      if (available && requestId === historyRequestId && term && !historyVisible.value)
        historyVisible.value = true
    })
    .catch(() => {})
    .finally(() => { historyChecking = false })
}

function backToLive(): void {
  historyVisible.value = false
  term?.scrollToBottom()
  term?.focus()
}

function onWheel(e: WheelEvent): void {
  if (!e.ctrlKey) return
  e.preventDefault()
  zoom(e.deltaY < 0 ? 1 : -1)
}

function zoom(delta: number): void {
  setFontSize(Math.min(28, Math.max(9, (term?.options.fontSize ?? props.fontSize) + delta)))
}

function setFontSize(size: number): void {
  if (!term || !fitAddon) return
  term.options.fontSize = size
  try {
    fitVisibleTerminal(true)
  } catch {
    /* 忽略 0 尺寸 */
  }
  emit('update:fontSize', size)
}

watch(
  () => props.font,
  () => {
    if (term) term.options.fontFamily = fontFamilyCss()
  }
)

watch(
  () => props.fontSize,
  (v) => {
    if (term && v !== term.options.fontSize) setFontSize(v)
  }
)

watch(
  () => appearance.terminalTheme,
  (theme) => {
    // xterm 支持运行时替换 theme；不重建实例，因此不会中断串口/SSH 会话。
    if (term) term.options.theme = toXtermTheme(theme)
  }
)

// ---------- 搜索 ----------
const searchOpen = ref(false)
const searchTerm = ref('')
const searchInfo = ref('')
const searchInput = ref<HTMLInputElement | null>(null)
/** 查找打开期间点击终端后置位：抑制 addon 偷换选区，doSearch 时复位 */
let selectionLocked = false
const liveSearchRefresh = new LiveSearchRefresh(() => {
  if (searchOpen.value && searchTerm.value && term && searchAddon) {
    refreshSearchHighlights(term, searchAddon, searchTerm.value, { decorations: SEARCH_DECORATIONS })
  }
})

function onSearchResults(r: { resultCount: number; resultIndex: number }): void {
  // 无结果或结果未变化时不显示计数
  if (r.resultCount === 0) searchInfo.value = t('terminal.noResults')
  else searchInfo.value = `${r.resultIndex + 1}/${r.resultCount}`
}

function openSearch(): void {
  searchOpen.value = true
  // 已有选区时以其为初始关键词（同浏览器 Ctrl+F 习惯）
  const sel = term?.getSelection()
  if (sel) {
    searchTerm.value = sel.trim().split(/\r?\n/)[0] ?? ''
  }
  requestAnimationFrame(() => searchInput.value?.focus())
  if (searchTerm.value) doSearch(true)
}

/** 重建 SearchAddon：dispose 时一并取消其内部 200ms 延时重选定时器
 *  （onWriteParsed 后它会 findPrevious(incremental) 重新选中命中项，
 *  把用户刚做的选区顶掉、光标跳回命中处——复制粘贴因此失效）。 */
function resetSearchAddon(): void {
  if (!term || !searchAddon) return
  searchAddon.dispose()
  searchAddon = new SearchAddon()
  term.loadAddon(searchAddon)
  searchAddon.onDidChangeResults(onSearchResults)
}

function closeSearch(refocus = true): void {
  liveSearchRefresh.cancel()
  searchOpen.value = false
  // 先解锁再清选区：锁定期间 clearSelection 被包装为空操作，不复位会清不掉
  selectionLocked = false
  resetSearchAddon()
  term?.clearSelection()
  if (refocus) term?.focus()
}

const SEARCH_DECORATIONS = {
  // 普通命中：亮黄底 + 深色文字（高对比，暗色终端上醒目）
  matchBackground: '#e6c229',
  matchBorder: '#000000',
  matchOverviewRuler: '#e6c229',
  // 当前项：亮橙红底 + 白色文字 + 白框，明显区别于普通命中
  activeMatchBackground: '#ff5f1f',
  activeMatchBorder: '#ffffff',
  activeMatchColorOverviewRuler: '#ff5f1f'
}

function doSearch(next: boolean): void {
  liveSearchRefresh.cancel()
  // 用户主动触发查找（输入/Enter/↑/↓）时解除选区锁定，命中导航恢复正常
  selectionLocked = false
  // 关键词被清空时也要清除查找高亮与选区，否则「删除后仍在查找」
  if (!searchTerm.value) {
    if (searchAddon) searchAddon.clearDecorations()
    term?.clearSelection()
    searchInfo.value = ''
    return
  }
  if (!searchAddon || !term) return
  // 无选区时（用户点过终端后 xterm 已清掉选区），addon 会从缓冲区最顶/最底开始搜，
  // 直接跳到 5000 行回滚缓冲的端点——看起来像「眼前的匹配文本找不到」。
  // 先在当前视口造一个 1 字符临时锚点选区，让查找从可视区域开始
  // （引擎随后的 clearSelection 会清掉锚点，再选中真正的命中项）。
  if (!term.getSelection() && rawSelect) {
    const row = next ? term.buffer.active.viewportY : term.buffer.active.viewportY + term.rows - 1
    rawSelect(0, row, 1)
  }
  if (next) searchAddon.findNext(searchTerm.value, { decorations: SEARCH_DECORATIONS })
  else searchAddon.findPrevious(searchTerm.value, { decorations: SEARCH_DECORATIONS })
}

function onSearchKeydown(e: KeyboardEvent): void {
  if (e.key === 'Enter') {
    e.preventDefault()
    doSearch(!e.shiftKey) // Enter 下一个，Shift+Enter 上一个
  } else if (e.key === 'Escape') {
    e.preventDefault()
    closeSearch()
  }
}

/** 查找框右键粘贴：Electron 输入框无默认右键菜单，手动把剪贴板内容插入光标处 */
async function onSearchContextmenu(e: MouseEvent): Promise<void> {
  e.preventDefault()
  const input = searchInput.value
  const text = await window.api.win.readClipboard()
  if (!text || !input) return
  const s = input.selectionStart ?? searchTerm.value.length
  const t = input.selectionEnd ?? s
  searchTerm.value = searchTerm.value.slice(0, s) + text + searchTerm.value.slice(t)
  doSearch(true)
  requestAnimationFrame(() => {
    input.focus()
    input.setSelectionRange(s + text.length, s + text.length)
  })
}

// ---------- 有序写入（在途计数 + 清屏排队） ----------
// 所有屏幕写入统一走 writeTerm：xterm 的 WriteBuffer 按接受顺序解析，
// 回调在对应块解析完后触发。清屏（clear）不能在写入间隙立即执行——
// 已交给 xterm 的在途块一定会在清屏之后画出来，用户看到「清完又冒出一屏」，
// 因此 clear 排队到所有在途块落地后执行。
let inFlightWrites = 0
/** 待执行的清屏（见 clear()）：等待期间新到的帧早于清屏落地，属于被清历史 */
let clearPending: (() => void) | null = null

function writeTerm(text: string, done?: () => void): void {
  if (!term || !text) {
    // 无可解析内容（vtguard 整批拦下/组件未挂载）：立即回调，别让上游 ACK 悬空
    done?.()
    return
  }
  inFlightWrites++
  let settled = false
  const settle = (): void => {
    if (settled) return
    settled = true
    inFlightWrites--
    done?.()
    if (inFlightWrites <= 0 && clearPending) {
      const run = clearPending
      clearPending = null
      run()
    }
  }
  try {
    term.write(text, settle)
  } catch {
    // 极端情况下 xterm 可能抛（实例已释放）：当作已落地继续，不中断后续数据
    settle()
  }
}

/** 时间戳逐行补戳逻辑见 shared/logtext.ts 的 stampLines（纯函数，可单测） */
let midLine = false
/** 回滚保护：跨批拼回被切开的序列，命中即回报（逻辑见 shared/vtguard.ts） */
const vtGuard = new VtGuard()

function write(text: string, done?: () => void): void {
  if (!text) { done?.(); return }
  // 回滚保护先做：CSI 3J / ESC c 会销毁已滚出屏幕的内容，且日志里被剥掉看不见。
  // （备用屏序列只统计不改写——中和它会把全屏程序画到主屏上覆盖现有内容，见 vtguard.ts 文件头）
  let src = text
  if (props.guardScrollback) {
    const g = vtGuard.push(text)
    src = g.out
    // 只在实际中和了序列时上报（备用屏是原样放行的，不能对用户说「已拦下」）
    if (g.stats.eraseScrollback > 0 || g.stats.hardReset > 0) emit('guard', g.stats)
    // 备用屏单独上报：只用于可追溯（写进日志/提示一次），不改写字节
    if (g.stats.altScreen > 0) emit('altscreen', g.stats.altScreen)
    if (!src) { done?.(); return }
  }
  if (!props.showTime) {
    writeTerm(src, done)
    midLine = !/[\r\n]$/.test(src)
    return
  }
  const r = stampLines(src, `\x1b[90m[${fmtStamp()}]\x1b[0m `, midLine)
  writeTerm(r.out, done)
  midLine = r.midLine
}

/** 灌入本地灰色提示行 */
function info(text: string): void {
  writeTerm(`\x1b[90m[DevKit] ${text}\x1b[0m\r\n`)
  midLine = false
}

/**
 * 清屏（含滚动缓冲区）；清屏后光标回到行首。
 * 在途块拦不住（xterm 的 WriteBuffer 没有取消接口，已经交给它的块一定会画出来），
 * 所以排队到在途块落地后再真正清屏——等待期间新到的帧先落地再被清，属于被清历史。
 */
function clear(): void {
  historyRequestId++
  historyVisible.value = false
  vtGuard.reset()
  const doClear = (): void => {
    term?.clear()
    term?.write('\x1b[2J\x1b[H')
    midLine = false
  }
  if (inFlightWrites > 0) {
    clearPending = doClear
    return
  }
  doClear()
}

/**
 * 把终端从「上一会话遗留的 VT 状态」里拉回来，但保留回滚内容（重开串口时调用）。
 * 场景：设备在备用屏里断线（vi/top 被打断），不退出就再也看不到主屏历史。
 *
 * `?1049l` **只在确实处于备用屏时才发**：在主屏上发它会让 xterm 的 restoreCursor()
 * 把光标倒回未初始化的 savedY=0，新会话的输出就会原地上覆回滚顶部
 * （实测见 tests/probes/normal-screen-1049l-probe.js：顶部历史被覆盖成新内容）。
 * DECSTR(`ESC[!p`) 只复位模式，不碰光标，单独发对主屏无副作用；但它**不能**退出备用屏
 * （实测见 altscreen-exit-strategy-probe.js），所以两者按需组合。
 */
function resetVtState(): void {
  // 是否真的在备用屏，以 xterm 的 buffer.active.type 为准（与「保护回滚」开关无关，权威）
  vtGuard.reset()
  writeTerm(reopenResetSequence(term?.buffer.active.type === 'alternate' ? 'alternate' : 'normal'))
  midLine = false
}

function focus(): void {
  term?.focus()
}

/**
 * A hidden serial session has skipped older output, but the current xterm
 * scrollback is still valuable. Retire stale VT/parser state without RIS
 * (ESC c): RIS would wipe all the lines the user expects to scroll through.
 */
function resync(): void {
  vtGuard.reset()
  closeSearch(false)
  const screen = term?.buffer.active.type === 'alternate' ? 'alternate' : 'normal'
  writeTerm(reopenResetSequence(screen) + '\x1b[0m\r\n')
  midLine = false
}

function reset(): void {
  historyRequestId++
  historyVisible.value = false
  closeSearch(false)
  // Queue reset after already accepted frames, preserving parser/ACK ordering.
  vtGuard.reset()
  writeTerm('\x1bc')
  midLine = false
}

defineExpose({ write, info, clear, reset, resync, resetVtState, focus, openSearch })
</script>

<template>
  <div class="term-wrap">
    <div v-if="searchOpen" class="search-bar">
      <input
        ref="searchInput"
        v-model="searchTerm"
        class="search-input"
        :placeholder="t('terminal.search')"
        @keydown="onSearchKeydown"
        @input="doSearch(true)"
        @contextmenu="onSearchContextmenu"
      />
      <span class="search-info">{{ searchInfo }}</span>
      <button class="search-btn" :title="t('terminal.previousMatch')" @click="doSearch(false)">↑</button>
      <button class="search-btn" :title="t('terminal.nextMatch')" @click="doSearch(true)">↓</button>
      <button class="search-btn" :title="t('terminal.closeSearch')" @click="closeSearch()">×</button>
    </div>
    <div class="term-stage">
      <div
        ref="termBox"
        class="term mono"
        :style="{ background: appearance.terminalTheme.background }"
      ></div>
      <TerminalHistoryInline
        v-if="historyVisible && props.historyPanelId"
        :panel-id="props.historyPanelId"
        :font="fontFamilyCss()"
        :font-size="props.fontSize"
        :show-time="props.showTime"
        :foreground="appearance.terminalTheme.foreground"
        :background="appearance.terminalTheme.background"
        @live="backToLive"
      />
    </div>
  </div>
</template>

<style scoped>
.mono {
  font-family: var(--font-mono);
}

/* min-width:0 是必需的：xterm 会把 .xterm-screen 撑到「列数 × 字符宽」的固有宽度，
 * flex 子项默认 min-width:auto 不肯收缩，于是容器被屏幕反向撑宽 → FitAddon 按更宽的
 * 父元素算出更多列 → 再撑宽……字号越大循环越猛（表现为放大后只有宽度变、高度不变，
 * 以及空闲时 ResizeObserver↔fit 反复触发造成的画面闪烁）。overflow:hidden 兜底裁掉
 * 一瞬间的越界，避免出现横向滚动条。 */
.term-wrap {
  flex: 1;
  min-width: 0;
  min-height: 0;
  display: flex;
  flex-direction: column;
  position: relative;
}

.term-stage {
  flex: 1;
  min-width: 0;
  min-height: 0;
  display: flex;
  position: relative;
  overflow: hidden;
}

.term {
  flex: 1;
  min-width: 0;
  min-height: 0;
  overflow: hidden;
  border: 1px solid var(--el-border-color-lighter);
  border-radius: 8px;
  /* 内边距不放在容器上：FitAddon 只扣除 xterm 元素自身的 padding，容器 padding 会让行数算多导致底部文字被截断/压到底栏下方 */
  padding: 0;
  box-shadow: inset 0 1px 3px rgba(0, 0, 0, 0.25);
}

.term :deep(.xterm) {
  padding: 6px 8px;
}

.term :deep(.xterm .xterm-viewport) {
  background: transparent;
}

.search-bar {
  display: flex;
  align-items: center;
  gap: 6px;
  padding: 4px 6px;
  margin-bottom: 6px;
  background: var(--el-bg-color);
  border: 1px solid var(--el-border-color-lighter);
  border-radius: 8px;
  box-shadow: 0 1px 2px rgba(0, 0, 0, 0.06);
}

.search-input {
  width: 200px;
  height: 26px;
  padding: 0 8px;
  font-size: 12px;
  font-family: var(--font-mono);
  color: var(--el-text-color-primary);
  background: var(--el-fill-color-blank);
  border: 1px solid var(--el-border-color);
  border-radius: 4px;
  outline: none;
}

.search-input:focus {
  border-color: var(--el-color-primary);
}

.search-info {
  font-size: 12px;
  font-family: var(--font-mono);
  color: var(--el-text-color-secondary);
  min-width: 52px;
  text-align: center;
}

.search-btn {
  width: 24px;
  height: 24px;
  padding: 0;
  font-size: 13px;
  line-height: 1;
  color: var(--el-text-color-regular);
  background: var(--el-fill-color);
  border: none;
  border-radius: 4px;
  cursor: pointer;
}

.search-btn:hover {
  background: var(--el-fill-color-darker);
  color: var(--el-text-color-primary);
}
</style>

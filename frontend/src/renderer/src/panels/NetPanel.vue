<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, reactive, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { usePanelMessage } from '@renderer/composables/panelOverlays'
import {
  Connection,
  Delete,
  Promotion,
  Refresh,
  SwitchButton,
  VideoPause
} from '@element-plus/icons-vue'
import SerialDevicePlugins from '@renderer/components/SerialDevicePlugins.vue'
import type { NetConfig, NetMode, NetParams } from '../../../shared/net'
import { DEFAULT_NET_PARAMS } from '../../../shared/net'
import { useTabStore } from '@renderer/stores/tabs'

const ElMessage = usePanelMessage()
const { t, locale } = useI18n()

const props = defineProps<{ panelId: string }>()
const tabStore = useTabStore()

interface PeerInfo {
  id: string
  remote: string
}

interface TermLine {
  dir: 'rx' | 'tx' | 'info'
  peer: string
  text: string
  hex: string
  time: number
}

interface DataEvt {
  hex: string
  text: string
  bytes: number
  time: number
  peer: string
  rxBytes: number
  txBytes: number
}

const params = reactive<NetParams>({ ...DEFAULT_NET_PARAMS })
const running = ref(false)
const activeMode = computed<NetMode>(() => params.mode)
const rxBytes = ref(0)
const txBytes = ref(0)
const clients = ref<PeerInfo[]>([])
const targetId = ref('') // TCP Server：空 = 广播

const lines = ref<TermLine[]>([])
const displayHex = ref(false)
const showTimestamp = ref(false)
const paused = ref(false)
const termBox = ref<HTMLElement | null>(null)

const sendMode = ref<'ascii' | 'hex'>('ascii')
const sendText = ref('')
const sendNewline = ref<'none' | 'crlf' | 'lf' | 'cr'>('crlf')
const loopOn = ref(false)
const loopPeriod = ref(1000)
let loopTimer: ReturnType<typeof setInterval> | null = null

// ---------- 可拖拽分栏比例（持久化到 localStorage） ----------
const NET_LAYOUT_KEY = 'devkit.net.layout.v1'
const DEFAULT_COMPOSER_H = 152
const DEFAULT_SEND_BTN_W = 112
const netPanelRef = ref<HTMLElement | null>(null)
const composerHeight = ref(DEFAULT_COMPOSER_H)
const sendBtnWidth = ref(DEFAULT_SEND_BTN_W)
const draggingAxis = ref<'v' | 'h' | null>(null)

function loadLayoutPrefs(): void {
  try {
    const raw = localStorage.getItem(NET_LAYOUT_KEY)
    if (!raw) return
    const parsed = JSON.parse(raw) as { composerHeight?: number; sendBtnWidth?: number }
    if (typeof parsed.composerHeight === 'number' && Number.isFinite(parsed.composerHeight)) {
      composerHeight.value = Math.max(108, Math.min(520, Math.round(parsed.composerHeight)))
    }
    if (typeof parsed.sendBtnWidth === 'number' && Number.isFinite(parsed.sendBtnWidth)) {
      sendBtnWidth.value = Math.max(88, Math.min(260, Math.round(parsed.sendBtnWidth)))
    }
  } catch {
    /* ignore */
  }
}

function saveLayoutPrefs(): void {
  try {
    localStorage.setItem(
      NET_LAYOUT_KEY,
      JSON.stringify({ composerHeight: composerHeight.value, sendBtnWidth: sendBtnWidth.value })
    )
  } catch {
    /* ignore */
  }
}

function startVerticalDrag(e: PointerEvent): void {
  if (e.button !== 0) return
  e.preventDefault()
  const startY = e.clientY
  const startH = composerHeight.value
  const panelH = netPanelRef.value?.clientHeight ?? 700
  const maxH = Math.max(180, Math.floor(panelH * 0.7))
  draggingAxis.value = 'v'
  document.body.style.cursor = 'row-resize'
  document.body.style.userSelect = 'none'

  const onMove = (ev: PointerEvent): void => {
    const dy = startY - ev.clientY
    composerHeight.value = Math.max(108, Math.min(maxH, Math.round(startH + dy)))
  }
  const onUp = (): void => {
    draggingAxis.value = null
    document.body.style.cursor = ''
    document.body.style.userSelect = ''
    window.removeEventListener('pointermove', onMove)
    window.removeEventListener('pointerup', onUp)
    window.removeEventListener('pointercancel', onUp)
    saveLayoutPrefs()
  }
  window.addEventListener('pointermove', onMove)
  window.addEventListener('pointerup', onUp)
  window.addEventListener('pointercancel', onUp)
}

function resetVerticalSplit(): void {
  composerHeight.value = DEFAULT_COMPOSER_H
  saveLayoutPrefs()
}

function startHorizontalDrag(e: PointerEvent): void {
  if (e.button !== 0) return
  e.preventDefault()
  const startX = e.clientX
  const startW = sendBtnWidth.value
  draggingAxis.value = 'h'
  document.body.style.cursor = 'col-resize'
  document.body.style.userSelect = 'none'

  const onMove = (ev: PointerEvent): void => {
    const dx = startX - ev.clientX
    sendBtnWidth.value = Math.max(88, Math.min(260, Math.round(startW + dx)))
  }
  const onUp = (): void => {
    draggingAxis.value = null
    document.body.style.cursor = ''
    document.body.style.userSelect = ''
    window.removeEventListener('pointermove', onMove)
    window.removeEventListener('pointerup', onUp)
    window.removeEventListener('pointercancel', onUp)
    saveLayoutPrefs()
  }
  window.addEventListener('pointermove', onMove)
  window.addEventListener('pointerup', onUp)
  window.addEventListener('pointercancel', onUp)
}

function resetHorizontalSplit(): void {
  sendBtnWidth.value = DEFAULT_SEND_BTN_W
  saveLayoutPrefs()
}

let unsubs: Array<() => void> = []

/** 标签页随模式与地址命名 */
watch(
  [params, locale],
  () => {
    const label =
      params.mode === 'tcp-server'
        ? t('net.tabTcpServer', { port: params.localPort })
        : params.mode === 'tcp-client'
          ? t('net.tabTcpClient', { host: params.host, port: params.port })
          : t('net.tabUdp', { port: params.localPort })
    tabStore.rename(props.panelId, label)
  },
  { deep: true, immediate: true }
)

const modeLabel = computed(
  () => ({ 'tcp-server': t('net.tcpServer'), 'tcp-client': t('net.tcpClient'), udp: t('net.udp') })[activeMode.value]
)

function fmtBytes(n: number): string {
  if (n >= 1048576) return `${(n / 1048576).toFixed(2)} MB`
  if (n >= 1024) return `${(n / 1024).toFixed(1)} KB`
  return `${n} B`
}

// ---------- 初始化 ----------
onMounted(async () => {
  loadLayoutPrefs()
  unsubs.push(
    window.api.on('net', props.panelId, 'data', (p) => {
      const d = p as DataEvt
      rxBytes.value = d.rxBytes
      txBytes.value = d.txBytes
      pushLine('rx', d.peer, d.text, d.hex, d.time)
    }),
    window.api.on('net', props.panelId, 'tx', (p) => {
      const d = p as DataEvt & { target: string }
      rxBytes.value = d.rxBytes
      txBytes.value = d.txBytes
      pushLine('tx', d.target || (activeMode.value === 'tcp-client' ? params.host : t('net.broadcast')), d.text, d.hex, d.time)
    }),
    window.api.on('net', props.panelId, 'clients', (p) => {
      clients.value = (p as { clients: PeerInfo[] }).clients
    }),
    window.api.on('net', props.panelId, 'status', (p) => {
      const s = p as { running: boolean; params: NetParams | null }
      running.value = s.running
      if (!s.running) {
        clients.value = []
        stopLoop()
      }
    }),
    window.api.on('net', props.panelId, 'error', (p) => {
      ElMessage.warning(t('net.netError', { message: (p as { message: string }).message }))
    })
  )
  const res = (await window.api.invoke('net', 'attach', props.panelId)) as { config: NetConfig }
  Object.assign(params, res.config.last)
  displayHex.value = res.config.displayHex
  showTimestamp.value = res.config.showTimestamp
  pushLine('info', t('net.readyInfo'), '', '', Date.now())
})

onUnmounted(() => {
  unsubs.forEach((u) => u())
  unsubs = []
  stopLoop()
  window.api.invoke('net', 'dispose', props.panelId).catch(() => {})
})

function pushLine(dir: TermLine['dir'], peer: string, text: string, hex: string, time: number): void {
  lines.value.push({ dir, peer, text, hex, time })
  if (lines.value.length > 5000) lines.value.splice(0, lines.value.length - 5000)
  if (!paused.value) {
    void nextTick(() => {
      const box = termBox.value
      if (box) box.scrollTop = box.scrollHeight
    })
  }
}

// ---------- 启停 ----------
async function start(): Promise<void> {
  const res = (await window.api.invoke('net', 'start', props.panelId, { ...params })) as {
    ok: boolean
    error?: string
  }
  if (res.ok) {
    running.value = true
    const desc =
      params.mode === 'tcp-server'
        ? t('net.listeningInfo', { port: params.localPort })
        : params.mode === 'tcp-client'
          ? t('net.connectedInfo', { host: params.host, port: params.port })
          : t('net.udpBoundInfo', { localPort: params.localPort, host: params.host, port: params.port })
    pushLine('info', desc, '', '', Date.now())
  } else {
    ElMessage.error(t('net.startFailed', { error: res.error ?? '' }))
  }
}

async function stop(): Promise<void> {
  stopLoop()
  await window.api.invoke('net', 'stop', props.panelId)
  running.value = false
  clients.value = []
  pushLine('info', t('net.stopped'), '', '', Date.now())
}

// ---------- 发送 ----------
function doSend(text: string, mode: 'ascii' | 'hex', newline: 'none' | 'crlf' | 'lf' | 'cr'): void {
  if (!running.value) {
    ElMessage.warning(t('net.notStarted'))
    return
  }
  window.api
    .invoke('net', 'send', props.panelId, {
      mode,
      text,
      newline,
      targetId: params.mode === 'tcp-server' ? targetId.value || undefined : undefined
    })
    .then((res) => {
      const r = res as { ok: boolean; error?: string }
      if (!r.ok) ElMessage.error(r.error)
    })
    .catch(() => {})
}

function send(): void {
  doSend(sendText.value, sendMode.value, sendNewline.value)
}

function startLoop(): void {
  if (loopOn.value) return
  if (!running.value) {
    ElMessage.warning(t('net.notStarted'))
    return
  }
  if (!sendText.value.trim()) {
    ElMessage.warning(t('net.enterContentFirst'))
    return
  }
  loopOn.value = true
  const text = sendText.value
  const mode = sendMode.value
  const nl = sendNewline.value
  doSend(text, mode, nl)
  loopTimer = setInterval(() => doSend(text, mode, nl), Math.max(20, loopPeriod.value))
}

function stopLoop(): void {
  loopOn.value = false
  if (loopTimer) {
    clearInterval(loopTimer)
    loopTimer = null
  }
}

// ---------- 终端 ----------
function clearTerm(): void {
  lines.value = []
  rxBytes.value = 0
  txBytes.value = 0
}

function fmtTime(t: number): string {
  const d = new Date(t)
  const p = (n: number, w = 2): string => n.toString().padStart(w, '0')
  return `${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}.${p(d.getMilliseconds(), 3)}`
}

function lineBody(l: TermLine): string {
  const shown = displayHex.value ? l.hex : l.text
  return shown.replace(/\r/g, '\\r').replace(/\n/g, '\\n').replace(/\t/g, '\\t')
}

// ---------- 配置 ----------
async function persistConfig(): Promise<void> {
  const cfg: NetConfig = {
    last: { ...params },
    displayHex: displayHex.value,
    showTimestamp: showTimestamp.value
  }
  await window.api.invoke('net', 'config:set', props.panelId, cfg)
}
</script>

<template>
  <div ref="netPanelRef" class="panel net-panel" :class="{ 'is-dragging': draggingAxis !== null }">
    <!-- 顶部连接控制栏 -->
    <section class="net-card net-header">
      <div class="conn-bar">
        <el-radio-group v-model="params.mode" :disabled="running" size="small" @change="persistConfig">
          <el-radio-button value="tcp-server">{{ t('net.tcpServer') }}</el-radio-button>
          <el-radio-button value="tcp-client">{{ t('net.tcpClient') }}</el-radio-button>
          <el-radio-button value="udp">{{ t('net.udp') }}</el-radio-button>
        </el-radio-group>

        <div class="conn-fields">
          <template v-if="params.mode === 'tcp-server'">
            <label class="field">
              <span class="lbl">{{ t('net.localPort') }}</span>
              <el-input-number
                v-model="params.localPort"
                :min="1"
                :max="65535"
                :controls="false"
                size="small"
                :disabled="running"
                style="width: 92px"
                @change="persistConfig"
              />
            </label>
          </template>

          <template v-else-if="params.mode === 'tcp-client'">
            <label class="field">
              <span class="lbl">{{ t('net.targetAddress') }}</span>
              <el-input
                v-model="params.host"
                :disabled="running"
                size="small"
                style="width: 164px"
                @change="persistConfig"
              />
            </label>
            <label class="field">
              <span class="lbl">{{ t('net.port') }}</span>
              <el-input-number
                v-model="params.port"
                :min="1"
                :max="65535"
                :controls="false"
                size="small"
                :disabled="running"
                style="width: 88px"
                @change="persistConfig"
              />
            </label>
          </template>

          <template v-else>
            <label class="field">
              <span class="lbl">{{ t('net.localPort') }}</span>
              <el-input-number
                v-model="params.localPort"
                :min="1"
                :max="65535"
                :controls="false"
                size="small"
                :disabled="running"
                style="width: 84px"
                @change="persistConfig"
              />
            </label>
            <label class="field">
              <span class="lbl">{{ t('net.targetAddress') }}</span>
              <el-input
                v-model="params.host"
                :disabled="running"
                size="small"
                style="width: 148px"
                @change="persistConfig"
              />
            </label>
            <label class="field">
              <span class="lbl">{{ t('net.port') }}</span>
              <el-input-number
                v-model="params.port"
                :min="1"
                :max="65535"
                :controls="false"
                size="small"
                :disabled="running"
                style="width: 84px"
                @change="persistConfig"
              />
            </label>
          </template>

          <el-button
            v-if="!running"
            type="primary"
            size="small"
            :icon="Connection"
            @click="start"
          >
            {{ params.mode === 'tcp-client' ? t('net.connect') : t('net.start') }}
          </el-button>
          <el-button v-else type="danger" size="small" :icon="SwitchButton" @click="stop">
            {{ t('net.stop') }}
          </el-button>
        </div>

        <div class="conn-meta">
          <span class="status-pill" :class="{ active: running }">
            <i class="status-dot" />
            {{ running ? t('net.runningStatus', { mode: modeLabel }) : t('net.stopped') }}
          </span>
          <span class="counter-pill">
            <span class="c-tag rx">RX</span>
            <b>{{ fmtBytes(rxBytes) }}</b>
          </span>
          <span class="counter-pill">
            <span class="c-tag tx">TX</span>
            <b>{{ fmtBytes(txBytes) }}</b>
          </span>
        </div>
      </div>

      <!-- TCP Server 客户端列表 -->
      <div v-if="params.mode === 'tcp-server' && clients.length" class="client-row">
        <span class="lbl">{{ t('net.broadcastAll') }} / {{ clients.length }}</span>
        <el-radio-group v-model="targetId" size="small">
          <el-radio-button value="">{{ t('net.broadcastAll') }}</el-radio-button>
          <el-radio-button v-for="c in clients" :key="c.id" :value="c.id">
            {{ c.remote }}
          </el-radio-button>
        </el-radio-group>
      </div>
    </section>

    <!-- 中部收发监控控制台 -->
    <section class="net-card net-console">
      <div class="console-bar">
        <div class="console-bar-left">
          <el-radio-group v-model="displayHex" size="small" @change="persistConfig">
            <el-radio-button :value="false">ASCII</el-radio-button>
            <el-radio-button :value="true">HEX</el-radio-button>
          </el-radio-group>
          <el-checkbox v-model="showTimestamp" size="small" @change="persistConfig">
            {{ t('net.timestamp') }}
          </el-checkbox>
          <el-checkbox v-model="paused" size="small">{{ t('net.pauseScroll') }}</el-checkbox>
          <SerialDevicePlugins :panel-id="props.panelId" :connected="running" transport="net" />
        </div>
        <div class="console-bar-right">
          <el-button size="small" plain :icon="Delete" @click="clearTerm">
            {{ t('net.clear') }}
          </el-button>
        </div>
      </div>

      <div ref="termBox" class="term mono">
        <div v-for="(l, i) in lines" :key="i" class="term-line" :class="`is-${l.dir}`">
          <span v-if="showTimestamp" class="term-time">{{ fmtTime(l.time) }}</span>
          <span class="dir-badge" :class="`is-${l.dir}`">
            {{ l.dir === 'rx' ? 'RX' : l.dir === 'tx' ? 'TX' : 'SYS' }}
          </span>
          <span v-if="l.peer && l.dir !== 'info'" class="term-peer">[{{ l.peer }}]</span>
          <span class="term-text">{{ l.dir === 'info' ? l.peer : lineBody(l) }}</span>
        </div>
      </div>
    </section>

    <!-- 可拖拽上下分隔条（调节收发监控区与底部发送区比例，双击重置） -->
    <div
      class="net-v-splitter"
      :class="{ active: draggingAxis === 'v' }"
      title="拖动调节收发区比例（双击重置）"
      @pointerdown="startVerticalDrag"
      @dblclick="resetVerticalSplit"
    >
      <span class="splitter-grip" />
    </div>

    <!-- 底部发送区 -->
    <section class="net-card net-composer" :style="{ height: `${composerHeight}px` }">
      <div class="composer-opts">
        <div class="opts-left">
          <el-radio-group v-model="sendMode" size="small" :disabled="loopOn">
            <el-radio-button value="ascii">ASCII</el-radio-button>
            <el-radio-button value="hex">HEX</el-radio-button>
          </el-radio-group>

          <el-radio-group v-model="sendNewline" size="small" :disabled="loopOn">
            <el-radio-button value="none">{{ t('net.noNewline') }}</el-radio-button>
            <el-radio-button value="crlf">\r\n</el-radio-button>
            <el-radio-button value="lf">\n</el-radio-button>
            <el-radio-button value="cr">\r</el-radio-button>
          </el-radio-group>
        </div>

        <div class="opts-right">
          <div class="loop-group">
            <el-input-number
              v-model="loopPeriod"
              :min="20"
              :step="100"
              :controls="false"
              :disabled="loopOn"
              size="small"
              style="width: 78px"
            />
            <span class="unit-lbl">ms</span>
            <el-button
              v-if="!loopOn"
              size="small"
              plain
              :icon="Refresh"
              :disabled="!running"
              @click="startLoop"
            >
              {{ t('net.loop') }}
            </el-button>
            <el-button v-else type="danger" size="small" :icon="VideoPause" @click="stopLoop">
              {{ t('net.stopLoop') }}
            </el-button>
          </div>
        </div>
      </div>

      <div class="composer-body">
        <el-input
          v-model="sendText"
          type="textarea"
          resize="none"
          class="send-input mono"
          :placeholder="sendMode === 'hex' ? t('net.hexPlaceholder') : t('net.asciiPlaceholder')"
          :disabled="loopOn"
          @keydown.ctrl.enter="send"
        />
        <div
          class="net-h-splitter"
          :class="{ active: draggingAxis === 'h' }"
          title="拖动调节输入框与发送按钮比例（双击重置）"
          @pointerdown="startHorizontalDrag"
          @dblclick="resetHorizontalSplit"
        >
          <span class="splitter-grip-v" />
        </div>
        <el-button
          type="primary"
          class="send-btn"
          :style="{ width: `${sendBtnWidth}px` }"
          :disabled="!running || loopOn"
          @click="send"
        >
          <span class="send-btn-inner">
            <span class="send-btn-title">
              <el-icon><Promotion /></el-icon>
              <span>{{ t('net.send') }}</span>
            </span>
            <small class="send-kbd">Ctrl+Enter</small>
          </span>
        </el-button>
      </div>
    </section>
  </div>
</template>

<style scoped>
.net-panel {
  display: flex;
  flex-direction: column;
  height: 100%;
  gap: 0;
  padding: 10px 12px;
  overflow: hidden;
  box-sizing: border-box;
}

.net-header {
  padding: 10px 14px;
  margin-bottom: 8px;
  flex-shrink: 0;
}

.net-card {
  background: var(--el-bg-color-overlay);
  border: 1px solid var(--el-border-color-lighter);
  border-radius: 8px;
}

.mono {
  font-family: var(--font-mono);
}

.lbl {
  font-size: 12px;
  color: var(--el-text-color-secondary);
  white-space: nowrap;
}

.conn-bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  flex-wrap: wrap;
}

.conn-fields {
  display: flex;
  align-items: center;
  gap: 10px;
  flex-wrap: wrap;
}

.field {
  display: inline-flex;
  align-items: center;
  gap: 6px;
}

.conn-meta {
  display: flex;
  align-items: center;
  gap: 8px;
  margin-left: auto;
  flex-wrap: wrap;
}

.status-pill {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 3px 10px;
  border-radius: 999px;
  font-size: 12px;
  color: var(--el-text-color-secondary);
  background: var(--el-fill-color-dark);
  border: 1px solid var(--el-border-color-lighter);
}

.status-pill.active {
  color: var(--el-color-success);
  border-color: color-mix(in srgb, var(--el-color-success) 35%, transparent);
  background: color-mix(in srgb, var(--el-color-success) 10%, transparent);
}

.status-dot {
  width: 7px;
  height: 7px;
  border-radius: 50%;
  background: var(--el-text-color-placeholder);
}

.status-pill.active .status-dot {
  background: var(--el-color-success);
  box-shadow: 0 0 6px var(--el-color-success);
}

.counter-pill {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  padding: 3px 8px;
  border-radius: 6px;
  font-size: 12px;
  font-family: var(--font-mono);
  background: var(--el-fill-color-darker);
  border: 1px solid var(--el-border-color-lighter);
  color: var(--el-text-color-regular);
}

.c-tag {
  font-size: 10px;
  font-weight: 700;
  letter-spacing: 0.04em;
}

.c-tag.rx {
  color: #38bdf8;
}

.c-tag.tx {
  color: #fbbf24;
}

.client-row {
  margin-top: 10px;
  padding-top: 10px;
  border-top: 1px solid var(--el-border-color-lighter);
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 8px;
}

/* 中部控制台 */
.net-console {
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: column;
  overflow: hidden;
}

.console-bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  padding: 7px 12px;
  background: var(--el-fill-color-darker);
  border-bottom: 1px solid var(--el-border-color-lighter);
  flex-wrap: wrap;
}

.console-bar-left,
.console-bar-right {
  display: flex;
  align-items: center;
  gap: 12px;
  flex-wrap: wrap;
}

.term {
  flex: 1;
  min-height: 80px;
  overflow-y: auto;
  background: var(--el-bg-color-page);
  padding: 8px 12px;
  font-size: 12.5px;
  line-height: 1.6;
  color: var(--el-text-color-regular);
  white-space: pre-wrap;
  word-break: break-all;
}

.term-line {
  display: flex;
  align-items: baseline;
  gap: 7px;
  padding: 1px 4px;
  border-radius: 4px;
}

.term-line:hover {
  background: rgba(255, 255, 255, 0.03);
}

.term-time {
  color: var(--el-text-color-placeholder);
  font-size: 11px;
  flex: 0 0 auto;
}

.dir-badge {
  font-size: 10px;
  font-weight: 700;
  padding: 0 5px;
  border-radius: 3px;
  line-height: 1.5;
  flex: 0 0 auto;
}

.dir-badge.is-rx {
  color: #38bdf8;
  background: rgba(56, 189, 248, 0.14);
}

.dir-badge.is-tx {
  color: #fbbf24;
  background: rgba(251, 191, 36, 0.14);
}

.dir-badge.is-info {
  color: var(--el-text-color-secondary);
  background: var(--el-fill-color-dark);
}

.term-peer {
  color: var(--el-color-primary);
  font-size: 11.5px;
  flex: 0 0 auto;
}

.term-line.is-tx .term-text {
  color: #fcd34d;
}

.term-line.is-info .term-text {
  color: var(--el-text-color-secondary);
  font-style: italic;
}

/* 可拖拽分隔条 */
.net-v-splitter {
  height: 10px;
  flex: 0 0 10px;
  display: flex;
  align-items: center;
  justify-content: center;
  cursor: row-resize;
  user-select: none;
  touch-action: none;
}

.net-v-splitter .splitter-grip {
  width: 44px;
  height: 3px;
  border-radius: 999px;
  background: var(--el-border-color);
  transition: background-color 0.15s ease, width 0.15s ease;
}

.net-v-splitter:hover .splitter-grip,
.net-v-splitter.active .splitter-grip {
  width: 68px;
  background: var(--el-color-primary);
}

.net-h-splitter {
  width: 10px;
  flex: 0 0 10px;
  display: flex;
  align-items: center;
  justify-content: center;
  cursor: col-resize;
  user-select: none;
  touch-action: none;
}

.net-h-splitter .splitter-grip-v {
  width: 3px;
  height: 28px;
  border-radius: 999px;
  background: var(--el-border-color);
  transition: background-color 0.15s ease, height 0.15s ease;
}

.net-h-splitter:hover .splitter-grip-v,
.net-h-splitter.active .splitter-grip-v {
  height: 42px;
  background: var(--el-color-primary);
}

/* 底部发送区 */
.net-composer {
  flex: 0 0 auto;
  min-height: 108px;
  padding: 10px 12px;
  display: flex;
  flex-direction: column;
  gap: 8px;
  box-sizing: border-box;
  overflow: hidden;
}

.composer-opts {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  flex-wrap: wrap;
}

.opts-left,
.opts-right {
  display: flex;
  align-items: center;
  gap: 10px;
  flex-wrap: wrap;
}

.loop-group {
  display: inline-flex;
  align-items: center;
  gap: 6px;
}

.unit-lbl {
  font-size: 12px;
  color: var(--el-text-color-secondary);
  font-family: var(--font-mono);
}

.composer-body {
  flex: 1;
  min-height: 0;
  display: flex;
  align-items: stretch;
  gap: 0;
}

.send-input {
  flex: 1;
  min-width: 160px;
  height: 100%;
  display: flex;
}

.send-input :deep(.el-textarea__inner) {
  height: 100% !important;
  min-height: 46px !important;
}

.send-btn {
  flex: 0 0 auto;
  height: auto;
  min-width: 88px;
  padding: 8px 12px;
}

.send-btn-inner {
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 3px;
  line-height: 1.15;
}

.send-btn-title {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  font-weight: 600;
}

.send-kbd {
  font-size: 10px;
  opacity: 0.78;
  font-weight: 400;
}
</style>

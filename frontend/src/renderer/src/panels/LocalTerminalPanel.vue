<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from 'vue'
import { usePanelMessage } from '@renderer/composables/panelOverlays'
import { ArrowRight, FolderOpened, RefreshRight, Search, SwitchButton, VideoPlay } from '@element-plus/icons-vue'
import TerminalView from '@renderer/components/TerminalView.vue'
import TerminalHistory from '@renderer/components/TerminalHistory.vue'
import { useTerminalStream } from '../composables/useTerminalStream'
import QuickCmdManager from '@renderer/components/QuickCmdManager.vue'
import { useTabStore } from '@renderer/stores/tabs'
import { useSidebarDrag } from '../composables/useSidebarDrag'
import { useTermMacros } from '../composables/useTermMacros'
import { activateTermMacroTarget, registerTermMacroTarget } from '../composables/useTermMacroTargets'
import type { QuickCmdStep } from '../../../shared/term-macro'
import {
  DEFAULT_LOCAL_TERMINAL_CONFIG,
  normalizeLocalTerminalProfileId,
  type LocalTerminalAttachResult,
  type LocalTerminalConfig,
  type LocalTerminalExitEvent,
  type ShellProfile
} from '../../../shared/local-terminal'
import { useI18n } from 'vue-i18n'

const ElMessage = usePanelMessage()
const { t } = useI18n()

const props = defineProps<{ panelId: string }>()
const tabStore = useTabStore()
const recentShell = tabStore.sessionById(props.panelId)?.shell
const termView = ref<InstanceType<typeof TerminalView> | null>(null)
useTerminalStream('local-terminal', props.panelId, termView)

/** 左侧快捷命令栏宽度 + 折叠状态（随配置持久化，重启记忆） */
const quickCmdWidth = ref(220)
const quickCmdHidden = ref(false)
const { onMouseDown: onQuickCmdResize } = useSidebarDrag(quickCmdWidth, () => void persistConfig())

const profiles = ref<ShellProfile[]>([])
const profileId = ref(DEFAULT_LOCAL_TERMINAL_CONFIG.defaultProfileId)
const cwd = ref('')
const font = ref(DEFAULT_LOCAL_TERMINAL_CONFIG.font)
const fontSize = ref(DEFAULT_LOCAL_TERMINAL_CONFIG.fontSize)
const running = ref(false)
const starting = ref(false)
let pendingStartupInput: string[] = []
watch([running, starting], ([connected, pending]) => {
  tabStore.setConnection(props.panelId, connected ? 'connected' : pending ? 'connecting' : 'disconnected')
}, { immediate: true })
const activeProfileId = ref<string | undefined>()
const lastSize = ref({ cols: 120, rows: 30 })
const TERM_SIZES = [10, 11, 12, 13, 14, 15, 16, 17, 18, 20, 22, 24, 26, 28]
let unsubs: Array<() => void> = []

const selectedProfile = computed(() => profiles.value.find((item) => item.id === profileId.value))
const activeProfile = computed(() => profiles.value.find((item) => item.id === activeProfileId.value))
const availableProfiles = computed(() => profiles.value.filter((item) => item.available))
const windowsProfiles = computed(() => profiles.value.filter((item) => item.kind !== 'wsl'))
const wslProfiles = computed(() => profiles.value.filter((item) => item.kind === 'wsl'))
const profileChanged = computed(
  () => running.value && !!activeProfileId.value && activeProfileId.value !== profileId.value
)

function fallbackProfileId(): string {
  const normalized = normalizeLocalTerminalProfileId(profileId.value, profiles.value)
  if (profiles.value.some((item) => item.id === normalized && item.available)) return normalized
  return availableProfiles.value[0]?.id ?? normalized
}

async function persistConfig(): Promise<void> {
  const config: LocalTerminalConfig = {
    defaultProfileId: profileId.value,
    cwd: cwd.value,
    font: font.value,
    fontSize: fontSize.value,
    quickCmdWidth: quickCmdWidth.value,
    quickCmdHidden: quickCmdHidden.value
  }
  await window.api.invoke('local-terminal', 'config:set', props.panelId, config)
}

/** 快捷命令步骤执行器：本地终端写法（命令追加 \r；按键原样） */
function macroWriter(st: QuickCmdStep): void {
  if (st.type === 'key') {
    window.api.invoke('local-terminal', 'write', props.panelId, { text: st.key ?? '' }).catch(() => {})
    return
  }
  const text = (st.text ?? '') + (st.crlf && st.mode !== 'hex' ? '\r' : '')
  window.api.invoke('local-terminal', 'write', props.panelId, { text }).catch(() => {})
}

/**
 * 两个终端分屏时共用一条快捷命令栏（见 composables/useTermMacroTargets）：
 * 自带的命令栏不再显示，执行方式登记给共享栏；终端获得焦点即成为发送目标。
 */
const sharedCmds = computed(() => tabStore.sharesQuickCmds(props.panelId))
onUnmounted(
  registerTermMacroTarget({
    panelId: props.panelId,
    title: () => tabStore.sessionById(props.panelId)?.title,
    enabled: () => running.value,
    writer: macroWriter
  })
)

function toggleQuickCmd(): void {
  quickCmdHidden.value = !quickCmdHidden.value
  void persistConfig()
}

async function start(clearFirst = false): Promise<void> {
  if (starting.value) return
  const profile = selectedProfile.value
  if (!profile?.available) {
    ElMessage.warning(t(profile?.id === 'git-bash' ? 'terminal.unavailableGitBash' : 'terminal.unavailableShell'))
    return
  }
  starting.value = true
  try {
    if (clearFirst) termView.value?.clear()
    const result = (await window.api.invoke('local-terminal', 'start', props.panelId, {
      profileId: profileId.value,
      cwd: cwd.value,
      cols: lastSize.value.cols,
      rows: lastSize.value.rows
    })) as { ok: boolean; error?: string; cwd?: string; profile?: ShellProfile }
    if (!result.ok) {
      running.value = false
      pendingStartupInput = []
      ElMessage.error(t('terminal.startFailed', { error: result.error ?? t('terminal.unknownError') }))
      return
    }
    running.value = true
    const startedProfileId = result.profile?.id ?? profileId.value
    activeProfileId.value = startedProfileId
    profileId.value = startedProfileId
    if (result.cwd) cwd.value = result.cwd
    tabStore.rename(props.panelId, result.profile?.name ?? profile.name)
    tabStore.setConnection(props.panelId, 'connected', { shell: { profileId: startedProfileId, cwd: cwd.value } })
    termView.value?.focus()
    if (pendingStartupInput.length > 0) {
      const buffered = pendingStartupInput.join('')
      pendingStartupInput = []
      void window.api.invoke('local-terminal', 'write', props.panelId, { text: buffered })
    }
    void persistConfig()
  } finally {
    starting.value = false
  }
}

async function restart(): Promise<void> {
  await start(true)
}

async function stop(): Promise<void> {
  pendingStartupInput = []
  await window.api.invoke('local-terminal', 'kill', props.panelId)
  running.value = false
  activeProfileId.value = undefined
}

function onTermData(text: string): void {
  if (!running.value) {
    if (starting.value) pendingStartupInput.push(text)
    return
  }
  void window.api.invoke('local-terminal', 'write', props.panelId, { text })
}

function onTermResize(size: { cols: number; rows: number }): void {
  lastSize.value = size
  if (!running.value) return
  void window.api.invoke('local-terminal', 'resize', props.panelId, size)
}

function onFontSizeUpdate(size: number): void {
  fontSize.value = size
  void persistConfig()
}

function clearTerm(): void {
  void window.api.invoke('local-terminal', 'output:reset', props.panelId).catch((error) => ElMessage.error(String(error)))
}

function openSearch(): void {
  termView.value?.openSearch()
}

async function pickCwd(): Promise<void> {
  const result = (await window.api.invoke('local-terminal', 'cwd:pick', props.panelId)) as {
    ok: boolean
    path?: string
  }
  if (!result.ok || !result.path) return
  cwd.value = result.path
  await persistConfig()
}

async function onProfileChanged(): Promise<void> {
  await persistConfig()
}

async function onFontChanged(): Promise<void> {
  await persistConfig()
}

onMounted(async () => {
  unsubs.push(
    window.api.on('local-terminal', props.panelId, 'error', (payload) => { ElMessage.error((payload as { message: string }).message) }),
    window.api.on('local-terminal', props.panelId, 'exit', (payload) => {
      const evt = payload as LocalTerminalExitEvent
      running.value = false
      activeProfileId.value = undefined
      termView.value?.info(t('terminal.exited', { code: evt.exitCode }))
    }),
    window.api.on('local-terminal', props.panelId, 'status', (payload) => {
      const status = payload as { running?: boolean; profileId?: string; cwd?: string }
      if (typeof status.running === 'boolean') running.value = status.running
      if (status.profileId) activeProfileId.value = status.profileId
      if (status.cwd) cwd.value = status.cwd
    })
  )

  const result = (await window.api.invoke('local-terminal', 'attach', props.panelId)) as LocalTerminalAttachResult
  profiles.value = result.profiles
  profileId.value = recentShell?.profileId || result.config.defaultProfileId || DEFAULT_LOCAL_TERMINAL_CONFIG.defaultProfileId
  cwd.value = recentShell?.cwd ?? result.cwd ?? result.config.cwd ?? ''
  font.value = result.config.font || DEFAULT_LOCAL_TERMINAL_CONFIG.font
  fontSize.value = result.config.fontSize || DEFAULT_LOCAL_TERMINAL_CONFIG.fontSize
  if (result.config.quickCmdWidth) quickCmdWidth.value = result.config.quickCmdWidth
  if (result.config.quickCmdHidden) quickCmdHidden.value = result.config.quickCmdHidden
  running.value = result.running
  activeProfileId.value = result.activeProfileId
  profileId.value = running.value && activeProfileId.value ? activeProfileId.value : fallbackProfileId()

  if (availableProfiles.value.length === 0) {
    termView.value?.info(t('terminal.noShell'))
    return
  }
  if (!running.value) await start(false)
})

onUnmounted(() => {
  unsubs.forEach((fn) => fn())
  unsubs = []
  void window.api.invoke('local-terminal', 'dispose', props.panelId)
})
</script>

<template>
  <div class="panel local-terminal-panel">
    <div class="terminal-toolbar panel-section">
      <div class="toolbar-row">
        <span class="label">{{ t('terminal.terminal') }}</span>
        <el-select v-model="profileId" size="small" style="width: 240px" @change="onProfileChanged">
          <el-option-group label="Windows Shell">
            <el-option
              v-for="profile in windowsProfiles"
              :key="profile.id"
              :value="profile.id"
              :label="profile.source ? `${profile.name} · ${profile.source}` : profile.name"
              :disabled="!profile.available"
            />
          </el-option-group>
          <el-option-group v-if="wslProfiles.length" label="WSL">
            <el-option
              v-for="profile in wslProfiles"
              :key="profile.id"
              :value="profile.id"
              :label="profile.name"
            />
          </el-option-group>
        </el-select>

        <span class="label">{{ t('terminal.workingDirectory') }}</span>
        <el-input
          v-model="cwd"
          size="small"
          class="cwd-input"
          :placeholder="t('terminal.defaultHome')"
          @change="persistConfig"
        />
        <el-button size="small" :icon="FolderOpened" :title="t('terminal.chooseDirectory')" @click="pickCwd" />

        <el-button
          v-if="!running"
          type="primary"
          size="small"
          :icon="VideoPlay"
          :loading="starting"
          @click="start(false)"
        >{{ t('terminal.start') }}</el-button>
        <el-button v-else size="small" :type="profileChanged ? 'primary' : ''" :icon="RefreshRight" :loading="starting" @click="restart">
          {{ t(profileChanged ? 'terminal.switchShell' : 'terminal.restart') }}
        </el-button>
        <el-button v-if="running" size="small" type="danger" plain :icon="SwitchButton" @click="stop">{{ t('terminal.stop') }}</el-button>

        <!-- 状态并入同一行：原先单独占一行，把操作条撑成两行且右对齐只剩一个词 -->
        <span v-if="profileChanged" class="switch-hint">
          {{ t('workbench.switchProfileHint', { from: activeProfile?.name ?? activeProfileId, to: selectedProfile?.name ?? profileId }) }}
        </span>
        <span class="status" :class="{ online: running }">
          {{ running ? t('terminal.running', { name: activeProfile?.name ?? activeProfileId ?? profileId }) : t('terminal.stopped') }}
        </span>
      </div>
    </div>

    <div class="term-body">
      <!-- 快捷命令栏。与另一个终端分屏时整块不显示，由分屏左侧的共享栏代替 -->
      <template v-if="!quickCmdHidden && !sharedCmds">
        <div class="quick-cmd-col" :style="{ width: quickCmdWidth + 'px' }">
          <QuickCmdManager :enabled="running" :writer="macroWriter" />
        </div>
        <!-- 拖动调宽分隔条；中央折叠把手 -->
        <div class="sidebar-split" :title="t('terminal.resizeCommands')" @mousedown="onQuickCmdResize">
          <button class="split-toggle" :title="t('terminal.collapseCommands')" @mousedown.stop @click="toggleQuickCmd">
            <svg viewBox="0 0 8 12" width="7" height="10" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round">
              <path d="M6.5 1L1.5 6l5 5" />
            </svg>
          </button>
        </div>
      </template>

      <!-- 折叠后的细条：点击展开（与串口/SSH 一致） -->
      <div v-else-if="!sharedCmds" class="sidebar-collapsed" :title="t('terminal.expandCommands')" @click="toggleQuickCmd">
        <el-icon :size="16"><ArrowRight /></el-icon>
      </div>

      <!-- 终端（点进去或键盘聚焦进来，即成为共享快捷命令栏的发送目标） -->
      <div
        class="terminal-host"
        @pointerdown="activateTermMacroTarget(props.panelId)"
        @focusin="activateTermMacroTarget(props.panelId)"
      >
        <!-- 终端操作条压在终端上方通栏（与串口/SSH 一致）；
             原先 .terminal-host 是横向 flex，这条会变成一列竖排文字夹在快捷命令栏和终端之间 -->
        <div class="local-term-opts">
          <el-button size="small" text :icon="Search" :title="t('terminal.findTitle')" @click="openSearch">{{ t('terminal.find') }}</el-button>
          <el-button size="small" text @click="clearTerm">{{ t('terminal.clear') }}</el-button>
          <TerminalHistory tool="local-terminal" :panel-id="props.panelId" />
          <el-popover placement="bottom-end" :width="250" trigger="click">
            <template #reference><el-button size="small" class="local-display-button" text>{{ t('terminal.display') }}</el-button></template>
            <div class="panel-row">
              <el-select v-model="font" size="small" filterable allow-create style="width: 132px" @change="onFontChanged">
                <el-option value="Consolas" label="Consolas" />
                <el-option value="Cascadia Mono" label="Cascadia Mono" />
                <el-option value="Courier New" label="Courier New" />
              </el-select>
              <el-select v-model="fontSize" size="small" style="width: 72px" @change="onFontChanged">
                <el-option v-for="size in TERM_SIZES" :key="size" :value="size" :label="String(size)" />
              </el-select>
            </div>
          </el-popover>
        </div>
        <TerminalView
          ref="termView"
          :font-size="fontSize"
          :font="font"
          @update:font-size="onFontSizeUpdate"
          @data="onTermData"
          @resize="onTermResize"
        />
      </div>
    </div>
  </div>
</template>

<style scoped>
.local-terminal-panel { height:100%; overflow:hidden; padding:0; gap:0; }
/* 顶部配置栏：终端 / 工作目录 / 启动重启终止 + 状态；与串口、SSH 的连接栏同一套间距 */
.local-terminal-panel .terminal-toolbar { flex:none; padding:9px 14px; border-width:0 0 1px; border-radius:0; background:var(--el-bg-color-overlay); }
.local-terminal-panel .term-body { gap:0; }
/* 顶部内边距与 .local-term-opts 的 7px 对齐：快捷命令标题与终端工具栏同一水平线 */
.local-terminal-panel .quick-cmd-col { display:flex; flex-direction:column; padding:10px 10px 12px; overflow:hidden; background:var(--el-bg-color-overlay); }
.local-terminal-panel .terminal-host :deep(.term) { border:0; border-radius:0; box-shadow:none; padding:0; }
.local-terminal-panel .terminal-host :deep(.term .xterm) { padding:12px 14px; }
.local-term-opts { display:flex; align-items:center; flex-wrap:wrap; gap:6px; padding:7px 14px; background:var(--el-bg-color-overlay); border-bottom:1px solid var(--el-border-color-lighter); }
.local-term-opts :deep(.el-button) { margin:0; }
.local-term-opts .local-display-button { margin-inline-start:auto; }

.toolbar-row {
  display: flex;
  align-items: center;
  gap: 8px;
  min-width: 0;
}

.label {
  font-size: 12px;
  color: var(--el-text-color-secondary);
  white-space: nowrap;
}

.cwd-input {
  flex: 1;
  min-width: 180px;
}

.switch-hint {
  font-size: 12px;
  color: var(--el-color-warning);
  white-space: nowrap;
}

.status {
  margin-left: auto;
  font-size: 12px;
  color: var(--el-text-color-secondary);
  white-space: nowrap;
}

.status.online {
  color: var(--el-color-success);
}

.term-body {
  display: flex;
  flex: 1;
  min-height: 0;
  gap: 8px;
}

/* 快捷命令栏（VS Code 式）：可拖动调宽，分栏与终端之间留分隔条 */
.quick-cmd-col {
  flex: 0 0 auto;
  min-width: 150px;
  overflow-y: auto;
  border-right: 1px solid var(--el-border-color-lighter);
  padding-right: 12px;
}

.sidebar-split {
  flex: 0 0 4px;
  margin: 0 -2px;
  cursor: col-resize;
  border-radius: 2px;
  position: relative;
  z-index: 5;
}

.sidebar-split:hover {
  background: var(--el-color-primary);
  opacity: 0.5;
}

/* 分隔条中央的折叠把手：默认近乎隐没（透明底，只余浅灰细箭头），悬停才浮出底色与描边；
   mousedown.stop 避免点击把手被当成拖动调宽 */
.split-toggle {
  position: absolute;
  top: 50%;
  left: 50%;
  transform: translate(-50%, -50%);
  width: 12px;
  height: 32px;
  display: flex;
  align-items: center;
  justify-content: center;
  padding: 0;
  background: transparent;
  border: 1px solid transparent;
  border-radius: 6px;
  color: var(--el-text-color-placeholder);
  opacity: 0.45;
  cursor: pointer;
  transition:
    opacity 0.15s ease,
    background 0.15s ease,
    border-color 0.15s ease,
    color 0.15s ease;
  z-index: 6;
}

.sidebar-split:hover .split-toggle {
  opacity: 1;
}

.split-toggle:hover {
  background: var(--el-color-primary-light-9);
  border-color: var(--el-color-primary-light-7);
  color: var(--el-color-primary);
}

/* 折叠后的细条（VS Code 式，与串口/SSH 一致）：占 16px，点击展开 */
.sidebar-collapsed {
  flex: 0 0 auto;
  width: 16px;
  align-self: stretch;
  display: flex;
  align-items: center;
  justify-content: center;
  border-right: 1px solid var(--el-border-color-lighter);
  color: var(--el-text-color-secondary);
  cursor: pointer;
  transition: background 0.15s ease;
}

.sidebar-collapsed:hover {
  background: var(--el-fill-color);
  color: var(--el-color-primary);
}

.terminal-host {
  flex: 1;
  min-width: 0;
  min-height: 0;
  display: flex;
  flex-direction: column;
}

.local-term-opts { display:flex; align-items:center; flex-wrap:wrap; gap:6px; padding:7px 14px; background:var(--el-bg-color-overlay); border-bottom:1px solid var(--el-border-color-lighter); }
.local-term-opts :deep(.el-button) { margin:0; }
.local-term-opts .local-display-button { margin-inline-start:auto; }
</style>

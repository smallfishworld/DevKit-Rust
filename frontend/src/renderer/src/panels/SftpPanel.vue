<script setup lang="ts">
/**
 * SFTP 双栏文件管理器（对称分栏工作台）：
 * - 共享 SSH 终端已保存的会话预设，一键连接嵌入式 Linux 开发板
 * - 左栏：本地文件系统；中缝：批量上传(→) / 下载(←)；右栏：远端 SFTP 文件系统
 * - 支持目录递归上传下载、新建目录、重命名、删除、远端 chmod（内置 0755/0644 快捷按钮）
 * - 支持从操作系统拖入文件直接上传到当前远端目录；底部折叠式实时传输队列进度条
 */
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { usePanelMessage, usePanelMessageBox } from '@renderer/composables/panelOverlays'
import { useNativeFileDrop } from '@renderer/composables/useNativeFileDrop'
import {
  Delete,
  Document,
  Edit,
  Folder,
  FolderAdd,
  FolderOpened,
  Key,
  Refresh,
  Top
} from '@element-plus/icons-vue'
import { DEFAULT_SSH_PARAMS, type SshConfig, type SshParams, type SshSessionInfo } from '../../../shared/ssh'
import {
  formatFileSize,
  parseOctalMode,
  posixDirname,
  sortSftpEntries,
  type SftpEntry,
  type SftpListRes,
  type SftpSortKey,
  type SftpTransferItem
} from '../../../shared/sftp'

const props = defineProps<{ panelId: string }>()
const ElMessage = usePanelMessage()
const ElMessageBox = usePanelMessageBox()
const { t } = useI18n()

function call<T>(action: string, payload: unknown = {}): Promise<T> {
  return window.api.invoke('sftp', action, props.panelId, payload) as Promise<T>
}

// ---------- SSH 连接参数与共享预设 ----------
const params = ref<SshParams>({ ...DEFAULT_SSH_PARAMS })
const presets = ref<SshSessionInfo[]>([])
const selectedPreset = ref('')
const connected = ref(false)
const connecting = ref(false)

async function loadPresets(): Promise<void> {
  const cfg = await call<SshConfig>('presets')
  presets.value = cfg.sessions ?? []
  if (!params.value.host && cfg.last?.host) {
    params.value = { ...DEFAULT_SSH_PARAMS, ...cfg.last }
  }
}

function applyPreset(name: string): void {
  const found = presets.value.find((s) => s.name === name)
  if (found) params.value = { ...DEFAULT_SSH_PARAMS, ...found.params }
}

async function pickKey(): Promise<void> {
  const res = await call<{ ok: boolean; path?: string }>('pickKey')
  if (res.ok && res.path) params.value.privateKeyPath = res.path
}

async function toggleConnect(): Promise<void> {
  if (connected.value) {
    await call('disconnect')
    connected.value = false
    remoteEntries.value = []
    remoteSelected.value = new Set()
    return
  }
  if (!params.value.host.trim()) {
    ElMessage.warning(t('sshPanel.hostRequired'))
    return
  }
  connecting.value = true
  try {
    const res = await call<{ ok: boolean; homeDir?: string; error?: string }>('connect', {
      params: { ...params.value }
    })
    if (!res.ok) {
      ElMessage.error(res.error ?? t('sftp.connectFailed'))
      return
    }
    connected.value = true
    remoteDir.value = res.homeDir || '/'
    await refreshRemote()
    ElMessage.success(t('sftp.connected'))
  } catch (err) {
    ElMessage.error(err instanceof Error ? err.message : String(err))
  } finally {
    connecting.value = false
  }
}

// ---------- 本地与远端双栏状态 ----------
const localDir = ref('')
const localEntries = ref<SftpEntry[]>([])
const localSelected = ref<Set<string>>(new Set())
const localSort = ref<{ key: SftpSortKey; asc: boolean }>({ key: 'name', asc: true })
const localBusy = ref(false)

const remoteDir = ref('/')
const remoteEntries = ref<SftpEntry[]>([])
const remoteSelected = ref<Set<string>>(new Set())
const remoteSort = ref<{ key: SftpSortKey; asc: boolean }>({ key: 'name', asc: true })
const remoteBusy = ref(false)
const remoteDropOver = ref(false)

const sortedLocal = computed(() => sortSftpEntries(localEntries.value, localSort.value.key, localSort.value.asc))
const sortedRemote = computed(() => sortSftpEntries(remoteEntries.value, remoteSort.value.key, remoteSort.value.asc))

function toggleSort(side: 'local' | 'remote', key: SftpSortKey): void {
  const cur = side === 'local' ? localSort.value : remoteSort.value
  if (cur.key === key) cur.asc = !cur.asc
  else {
    cur.key = key
    cur.asc = true
  }
}

async function refreshLocal(dir?: string): Promise<void> {
  localBusy.value = true
  try {
    const res = await call<SftpListRes>('local:list', { dir: dir ?? localDir.value })
    if (!res.ok) {
      ElMessage.warning(res.error ?? t('sftp.listFailed'))
      return
    }
    localDir.value = res.dir
    localEntries.value = res.entries
    localSelected.value = new Set()
  } finally {
    localBusy.value = false
  }
}

async function refreshRemote(dir?: string): Promise<void> {
  if (!connected.value) return
  remoteBusy.value = true
  try {
    const res = await call<SftpListRes>('remote:list', { dir: dir ?? remoteDir.value })
    if (!res.ok) {
      ElMessage.warning(res.error ?? t('sftp.listFailed'))
      return
    }
    remoteDir.value = res.dir
    remoteEntries.value = res.entries
    remoteSelected.value = new Set()
  } finally {
    remoteBusy.value = false
  }
}

async function pickLocalDir(): Promise<void> {
  const res = await call<{ ok: boolean; path?: string }>('local:pickDir')
  if (res.ok && res.path) await refreshLocal(res.path)
}

function upLocal(): void {
  if (!localDir.value) return
  const norm = localDir.value.replace(/[\\/]+$/, '')
  const sep = norm.includes('\\') ? '\\' : '/'
  const idx = norm.lastIndexOf(sep)
  if (idx <= 0) {
    void refreshLocal(sep === '/' ? '/' : `${norm.slice(0, 2)}\\`)
    return
  }
  const parent = norm.slice(0, idx)
  void refreshLocal(parent.endsWith(':') ? `${parent}\\` : parent)
}

function upRemote(): void {
  void refreshRemote(posixDirname(remoteDir.value))
}

function toggleSelect(side: 'local' | 'remote', entryPath: string): void {
  const target = side === 'local' ? localSelected : remoteSelected
  const next = new Set(target.value)
  if (next.has(entryPath)) next.delete(entryPath)
  else next.add(entryPath)
  target.value = next
}

// ---------- 目录/文件 CRUD + chmod（内置面板级弹窗，支持分离窗口） ----------
const promptState = ref<{
  open: boolean
  kind: 'mkdir' | 'rename' | 'chmod'
  side: 'local' | 'remote'
  title: string
  hint: string
  value: string
  entry?: SftpEntry
}>({
  open: false,
  kind: 'mkdir',
  side: 'local',
  title: '',
  hint: '',
  value: ''
})

function createDir(side: 'local' | 'remote'): void {
  promptState.value = {
    open: true,
    kind: 'mkdir',
    side,
    title: t('sftp.newFolder'),
    hint: t('sftp.mkdirPrompt'),
    value: ''
  }
}

function renameEntry(side: 'local' | 'remote', entry: SftpEntry): void {
  promptState.value = {
    open: true,
    kind: 'rename',
    side,
    title: t('sftp.rename'),
    hint: t('sftp.renamePrompt'),
    value: entry.name,
    entry
  }
}

function chmodEntry(entry: SftpEntry): void {
  const curOctal = (entry.mode & 0o777).toString(8).padStart(3, '0')
  promptState.value = {
    open: true,
    kind: 'chmod',
    side: 'remote',
    title: `chmod ${entry.name}`,
    hint: t('sftp.chmodPrompt'),
    value: curOctal,
    entry
  }
}

async function submitPrompt(): Promise<void> {
  const p = promptState.value
  const val = p.value.trim()
  if (!val) return
  if (p.kind === 'mkdir') {
    const action = p.side === 'local' ? 'local:mkdir' : 'remote:mkdir'
    const dir = p.side === 'local' ? localDir.value : remoteDir.value
    const res = await call<{ ok: boolean; error?: string }>(action, { dir, name: val })
    p.open = false
    if (!res.ok) ElMessage.error(res.error ?? t('sftp.opFailed'))
    else if (p.side === 'local') await refreshLocal()
    else await refreshRemote()
  } else if (p.kind === 'rename' && p.entry) {
    if (val === p.entry.name) {
      p.open = false
      return
    }
    const res = await call<{ ok: boolean; error?: string }>(
      p.side === 'local' ? 'local:rename' : 'remote:rename',
      { oldPath: p.entry.path, newName: val }
    )
    p.open = false
    if (!res.ok) ElMessage.error(res.error ?? t('sftp.opFailed'))
    else if (p.side === 'local') await refreshLocal()
    else await refreshRemote()
  } else if (p.kind === 'chmod' && p.entry) {
    const parsed = parseOctalMode(val)
    if (parsed === null) {
      ElMessage.warning(t('sftp.invalidMode'))
      return
    }
    const res = await call<{ ok: boolean; error?: string }>('remote:chmod', {
      targetPath: p.entry.path,
      mode: parsed
    })
    p.open = false
    if (!res.ok) ElMessage.error(res.error ?? t('sftp.opFailed'))
    else {
      ElMessage.success(t('sftp.chmodOk'))
      await refreshRemote()
    }
  }
}

async function deleteEntry(side: 'local' | 'remote', entry: SftpEntry): Promise<void> {
  try {
    await ElMessageBox.confirm(t('sftp.deleteConfirm', { name: entry.name }), t('sftp.delete'), {
      type: 'warning',
      confirmButtonText: t('sshPanel.confirm'),
      cancelButtonText: t('sshPanel.cancel')
    })
  } catch {
    return
  }
  const res = await call<{ ok: boolean; error?: string }>(
    side === 'local' ? 'local:delete' : 'remote:delete',
    side === 'local' ? { targetPath: entry.path } : { targetPath: entry.path, isDir: entry.isDir }
  )
  if (!res.ok) ElMessage.error(res.error ?? t('sftp.opFailed'))
  else if (side === 'local') await refreshLocal()
  else await refreshRemote()
}

// ---------- 上传 / 下载 & 传输队列 ----------
const transfers = ref<SftpTransferItem[]>([])
const showQueue = ref(true)

async function uploadSelected(): Promise<void> {
  if (!connected.value) {
    ElMessage.info(t('sftp.connectFirst'))
    return
  }
  const list = localEntries.value.filter((e) => localSelected.value.has(e.path))
  if (!list.length) return
  let totalSkipped = 0
  for (const e of list) {
    try {
      const res = await call<{ ok: boolean; error?: string; skipped?: number }>('transfer:upload', {
        localPath: e.path,
        remoteDir: remoteDir.value
      })
      if (!res.ok) ElMessage.warning(`${e.name}: ${res.error ?? ''}`)
      else if (res.skipped) totalSkipped += res.skipped
    } catch (err) {
      ElMessage.warning(`${e.name}: ${err instanceof Error ? err.message : String(err)}`)
    }
  }
  if (totalSkipped > 0) ElMessage.warning(t('sftp.skippedSymlinks', { count: totalSkipped }))
  await refreshRemote()
}

async function downloadSelected(): Promise<void> {
  if (!connected.value || !localDir.value) return
  const list = remoteEntries.value.filter((e) => remoteSelected.value.has(e.path))
  if (!list.length) return
  let totalSkipped = 0
  for (const e of list) {
    try {
      const res = await call<{ ok: boolean; error?: string; skipped?: number }>('transfer:download', {
        remotePath: e.path,
        localDir: localDir.value,
        isDir: e.isDir
      })
      if (!res.ok) ElMessage.warning(`${e.name}: ${res.error ?? ''}`)
      else if (res.skipped) totalSkipped += res.skipped
    } catch (err) {
      ElMessage.warning(`${e.name}: ${err instanceof Error ? err.message : String(err)}`)
    }
  }
  if (totalSkipped > 0) ElMessage.warning(t('sftp.skippedSymlinks', { count: totalSkipped }))
  await refreshLocal()
}

const remotePaneRef = ref<HTMLElement | null>(null)

async function uploadDroppedPaths(paths: string[]): Promise<void> {
  if (!paths.length) return
  if (!connected.value) {
    ElMessage.info(t('sftp.connectFirst'))
    return
  }
  for (const p of paths) {
    try {
      await call('transfer:upload', { localPath: p, remoteDir: remoteDir.value })
    } catch {
      /* ignore */
    }
  }
  await refreshRemote()
}

useNativeFileDrop(remotePaneRef, {
  onOver: (over) => {
    remoteDropOver.value = over
  },
  onDrop: (paths) => uploadDroppedPaths(paths)
})

async function onDropRemote(e: DragEvent): Promise<void> {
  if (!e.dataTransfer?.types.includes('Files')) return
  e.preventDefault()
  remoteDropOver.value = false
  const paths: string[] = []
  for (const f of Array.from(e.dataTransfer.files)) {
    try {
      const p = window.api.dragPath(f)
      if (p) paths.push(p)
    } catch {
      /* ignore */
    }
  }
  await uploadDroppedPaths(paths)
}

function fmtDate(ms: number): string {
  if (!ms) return '—'
  const d = new Date(ms)
  const pad = (n: number) => String(n).padStart(2, '0')
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`
}

function pct(it: SftpTransferItem): number {
  if (it.status === 'done') return 100
  if (it.totalBytes <= 0) return 0
  return Math.min(100, Math.round((it.transferredBytes / it.totalBytes) * 100))
}

let offProgress: (() => void) | null = null
let offDisconnected: (() => void) | null = null
onMounted(async () => {
  await loadPresets()
  const home = await call<{ ok: boolean; dir: string }>('local:home')
  if (home.ok) await refreshLocal(home.dir)

  offProgress = window.api.on('sftp', props.panelId, 'progress', (data) => {
    const item = data as SftpTransferItem
    const idx = transfers.value.findIndex((x) => x.id === item.id)
    if (idx >= 0) transfers.value[idx] = item
    else transfers.value.unshift(item)
    if (transfers.value.length > 50) transfers.value.pop()
  })
  offDisconnected = window.api.on('sftp', props.panelId, 'disconnected', () => {
    connected.value = false
  })
})

onBeforeUnmount(() => {
  offProgress?.()
  offDisconnected?.()
})
</script>

<template>
  <div class="panel sftp-root">
    <!-- 顶部 SSH/SFTP 连接栏（与 SSH 终端共享预设） -->
    <div class="sftp-connbar">
      <el-select
        v-model="selectedPreset"
        size="small"
        style="width: 145px"
        clearable
        :placeholder="t('sshPanel.preset')"
        @change="applyPreset"
      >
        <el-option v-for="s in presets" :key="s.name" :value="s.name" :label="s.name" />
      </el-select>
      <el-input v-model="params.host" size="small" class="mono" style="width: 160px" :placeholder="t('sshPanel.hostPlaceholder')" :disabled="connected" />
      <el-input-number v-model="params.port" size="small" :min="1" :max="65535" :controls="false" style="width: 64px" :disabled="connected" />
      <el-input v-model="params.username" size="small" class="mono" style="width: 96px" :placeholder="t('sshPanel.username')" :disabled="connected" />
      <el-select v-model="params.authType" size="small" style="width: 82px" :disabled="connected">
        <el-option value="password" :label="t('sshPanel.password')" />
        <el-option value="key" :label="t('sshPanel.key')" />
      </el-select>
      <el-input
        v-if="params.authType === 'password'"
        v-model="params.password"
        size="small"
        type="password"
        show-password
        style="width: 130px"
        :placeholder="t('sshPanel.password')"
        :disabled="connected"
        @keydown.enter="toggleConnect"
      />
      <template v-else>
        <el-input
          v-model="params.privateKeyPath"
          size="small"
          class="mono"
          style="width: 150px"
          :placeholder="t('sshPanel.keyPath')"
          :disabled="connected"
        >
          <template #append>
            <el-button size="small" :icon="Key" :disabled="connected" @click="pickKey" />
          </template>
        </el-input>
        <el-input
          v-model="params.passphrase"
          size="small"
          type="password"
          show-password
          style="width: 118px"
          :placeholder="t('sftp.passphrasePlaceholder')"
          :disabled="connected"
          @keydown.enter="toggleConnect"
        />
      </template>
      <el-button
        size="small"
        :type="connected ? 'danger' : 'primary'"
        :loading="connecting"
        @click="toggleConnect"
      >
        {{ connected ? t('sshPanel.disconnect') : t('sshPanel.connect') }}
      </el-button>
      <el-tag size="small" :type="connected ? 'success' : 'info'" effect="plain">
        {{ connected ? t('connection.connected') : t('connection.disconnected') }}
      </el-tag>
    </div>

    <!-- 对称双栏主体：左栏本地 | 中缝传输控制 | 右栏远端 SFTP -->
    <div class="sftp-split">
      <!-- 左栏：本地目录 -->
      <div class="sftp-pane">
        <div class="pane-hdr">
          <span class="pane-badge">L</span>
          <el-input v-model="localDir" size="small" class="path-input mono" @keydown.enter="refreshLocal()" />
          <button class="hdr-btn" :title="t('sftp.browse')" @click="pickLocalDir"><el-icon><FolderOpened /></el-icon></button>
          <button class="hdr-btn" :title="t('sftp.up')" @click="upLocal"><el-icon><Top /></el-icon></button>
          <button class="hdr-btn" :title="t('sftp.newFolder')" @click="createDir('local')"><el-icon><FolderAdd /></el-icon></button>
          <button class="hdr-btn" :title="t('sftp.refresh')" @click="refreshLocal()"><el-icon><Refresh /></el-icon></button>
        </div>
        <div class="file-head local-grid">
          <span />
          <span class="sortable" @click="toggleSort('local', 'name')">{{ t('sftp.colName') }}</span>
          <span class="sortable col-r" @click="toggleSort('local', 'size')">{{ t('sftp.colSize') }}</span>
          <span class="sortable col-r" @click="toggleSort('local', 'mtime')">{{ t('sftp.colTime') }}</span>
        </div>
        <div v-loading="localBusy" class="file-list">
          <div
            v-for="e in sortedLocal"
            :key="e.path"
            class="file-row local-grid"
            :class="{ checked: localSelected.has(e.path) }"
            @dblclick="e.isDir && refreshLocal(e.path)"
          >
            <el-checkbox :model-value="localSelected.has(e.path)" @change="toggleSelect('local', e.path)" />
            <span class="f-name" :title="e.name">
              <el-icon class="f-ico" :class="{ dir: e.isDir }">
                <Folder v-if="e.isDir" />
                <Document v-else />
              </el-icon>
              <span class="mono truncate">{{ e.name }}</span>
            </span>
            <span class="col-r mono dim">{{ e.isDir ? '—' : formatFileSize(e.size) }}</span>
            <span class="col-r mono dim">{{ fmtDate(e.mtimeMs) }}</span>
            <span class="row-acts">
              <button class="act-btn" :title="t('sftp.rename')" @click.stop="renameEntry('local', e)"><el-icon><Edit /></el-icon></button>
              <button class="act-btn danger" :title="t('sftp.delete')" @click.stop="deleteEntry('local', e)"><el-icon><Delete /></el-icon></button>
            </span>
          </div>
        </div>
      </div>

      <!-- 中缝：上传 → / 下载 ← -->
      <div class="sftp-gutter">
        <button
          class="xfer-btn"
          :disabled="!connected || localSelected.size === 0"
          :title="t('sftp.uploadSelected')"
          @click="uploadSelected"
        >→</button>
        <button
          class="xfer-btn"
          :disabled="!connected || remoteSelected.size === 0"
          :title="t('sftp.downloadSelected')"
          @click="downloadSelected"
        >←</button>
      </div>

      <!-- 右栏：远端 SFTP 目录 -->
      <div
        ref="remotePaneRef"
        class="sftp-pane"
        :class="{ 'drop-over': remoteDropOver }"
        @dragover.prevent="remoteDropOver = true"
        @dragleave="remoteDropOver = false"
        @drop="onDropRemote"
      >
        <div class="pane-hdr">
          <span class="pane-badge">R</span>
          <el-input v-model="remoteDir" size="small" class="path-input mono" :disabled="!connected" @keydown.enter="refreshRemote()" />
          <button class="hdr-btn" :disabled="!connected" :title="t('sftp.up')" @click="upRemote"><el-icon><Top /></el-icon></button>
          <button class="hdr-btn" :disabled="!connected" :title="t('sftp.newFolder')" @click="createDir('remote')"><el-icon><FolderAdd /></el-icon></button>
          <button class="hdr-btn" :disabled="!connected" :title="t('sftp.refresh')" @click="refreshRemote()"><el-icon><Refresh /></el-icon></button>
        </div>
        <div class="file-head remote-grid">
          <span />
          <span class="sortable" @click="toggleSort('remote', 'name')">{{ t('sftp.colName') }}</span>
          <span class="sortable col-r" @click="toggleSort('remote', 'size')">{{ t('sftp.colSize') }}</span>
          <span class="col-r">{{ t('sftp.colPerms') }}</span>
          <span class="sortable col-r" @click="toggleSort('remote', 'mtime')">{{ t('sftp.colTime') }}</span>
        </div>
        <div v-loading="remoteBusy" class="file-list">
          <div v-if="!connected" class="empty-hint">{{ t('sftp.notConnectedHint') }}</div>
          <div
            v-for="e in sortedRemote"
            :key="e.path"
            class="file-row remote-grid"
            :class="{ checked: remoteSelected.has(e.path) }"
            @dblclick="e.isDir && refreshRemote(e.path)"
          >
            <el-checkbox :model-value="remoteSelected.has(e.path)" @change="toggleSelect('remote', e.path)" />
            <span class="f-name" :title="e.name">
              <el-icon class="f-ico" :class="{ dir: e.isDir }">
                <Folder v-if="e.isDir" />
                <Document v-else />
              </el-icon>
              <span class="mono truncate">{{ e.name }}</span>
            </span>
            <span class="col-r mono dim">{{ e.isDir ? '—' : formatFileSize(e.size) }}</span>
            <span class="col-r mono perms-link" :title="t('sftp.chmodTip')" @click.stop="chmodEntry(e)">
              {{ e.permissions }}
            </span>
            <span class="col-r mono dim">{{ fmtDate(e.mtimeMs) }}</span>
            <span class="row-acts">
              <button class="act-btn" :title="t('sftp.rename')" @click.stop="renameEntry('remote', e)"><el-icon><Edit /></el-icon></button>
              <button class="act-btn danger" :title="t('sftp.delete')" @click.stop="deleteEntry('remote', e)"><el-icon><Delete /></el-icon></button>
            </span>
          </div>
        </div>
      </div>
    </div>

    <!-- 底部传输队列抽屉 -->
    <div v-if="transfers.length" class="xfer-drawer">
      <div class="xfer-head" @click="showQueue = !showQueue">
        <span>{{ showQueue ? '▾' : '▸' }} {{ t('sftp.transferQueue', { count: transfers.length }) }}</span>
        <el-button size="small" text @click.stop="transfers = transfers.filter((x) => x.status === 'running')">
          {{ t('sftp.clearFinished') }}
        </el-button>
      </div>
      <div v-if="showQueue" class="xfer-list mono">
        <div v-for="it in transfers" :key="it.id" class="xfer-row">
          <span class="xfer-dir" :class="it.direction">{{ it.direction === 'upload' ? '↑ UP' : '↓ DN' }}</span>
          <span class="xfer-name truncate">{{ it.name }}</span>
          <el-progress :percentage="pct(it)" :status="it.status === 'error' ? 'exception' : it.status === 'done' ? 'success' : undefined" style="width: 140px" :stroke-width="6" />
          <span class="dim">{{ formatFileSize(it.transferredBytes) }} / {{ formatFileSize(it.totalBytes) }}</span>
          <span v-if="it.error" class="err-msg">{{ it.error }}</span>
        </div>
      </div>
    </div>

    <!-- 新建目录 / 重命名 / chmod 输入弹窗 -->
    <el-dialog v-model="promptState.open" :title="promptState.title" width="380px">
      <div class="dim" style="margin-bottom: 8px">{{ promptState.hint }}</div>
      <el-input v-model="promptState.value" size="small" class="mono" @keydown.enter="submitPrompt" />
      <div v-if="promptState.kind === 'chmod'" style="display: flex; gap: 6px; margin-top: 8px">
        <el-button size="small" plain @click="promptState.value = '755'">0755 (+x)</el-button>
        <el-button size="small" plain @click="promptState.value = '644'">0644</el-button>
        <el-button size="small" plain @click="promptState.value = '600'">0600</el-button>
      </div>
      <template #footer>
        <el-button size="small" @click="promptState.open = false">{{ t('sshPanel.cancel') }}</el-button>
        <el-button size="small" type="primary" @click="submitPrompt">{{ t('sshPanel.confirm') }}</el-button>
      </template>
    </el-dialog>
  </div>
</template>

<style scoped>
.sftp-root {
  display: flex;
  flex-direction: column;
  block-size: 100%;
  min-block-size: 0;
  padding: 0;
  overflow: clip;
  background: var(--el-bg-color-page);
}
.sftp-connbar {
  display: flex;
  align-items: safe center;
  gap: 6px;
  flex-wrap: wrap;
  padding: 5px 8px;
  background: var(--el-fill-color-lighter);
  border-block-end: 1px solid var(--el-border-color-lighter);
  flex-shrink: 0;
}
.sftp-split {
  flex: 1 1 0;
  min-block-size: 0;
  display: grid;
  grid-template-columns: minmax(0, 1fr) 40px minmax(0, 1fr);
  overflow: clip;
}
.sftp-pane {
  display: flex;
  flex-direction: column;
  min-inline-size: 0;
  min-block-size: 0;
  overflow: clip;
}
.sftp-pane.drop-over {
  box-shadow: inset 0 0 0 2px var(--el-color-primary);
}
.sftp-gutter {
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 10px;
  background: var(--el-fill-color-lighter);
  border-inline: 1px solid var(--el-border-color-lighter);
}
.xfer-btn {
  inline-size: 28px;
  block-size: 28px;
  border: 1px solid var(--el-border-color);
  border-radius: 5px;
  background: var(--el-bg-color);
  color: var(--el-color-primary);
  font-size: 14px;
  font-weight: 700;
  cursor: pointer;
}
.xfer-btn:hover:not(:disabled) {
  background: var(--el-color-primary);
  color: #fff;
  border-color: var(--el-color-primary);
}
.xfer-btn:disabled {
  opacity: 0.35;
  cursor: not-allowed;
}
.pane-hdr {
  display: flex;
  align-items: center;
  gap: 3px;
  block-size: 30px;
  padding-inline: 6px 4px;
  background: var(--el-fill-color-extra-light);
  border-block-end: 1px solid var(--el-border-color-lighter);
  flex-shrink: 0;
}
.pane-badge {
  flex: 0 0 18px;
  block-size: 18px;
  line-height: 18px;
  text-align: center;
  border-radius: 3px;
  font-family: var(--font-mono);
  font-size: 10px;
  font-weight: 700;
  color: var(--el-text-color-secondary);
  background: var(--el-fill-color);
  user-select: none;
}
.path-input {
  flex: 1 1 0;
  min-inline-size: 0;
}
.path-input :deep(.el-input__wrapper) {
  background: transparent;
  box-shadow: none !important;
  padding-inline: 4px;
}
.hdr-btn,
.act-btn {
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
  flex-shrink: 0;
}
.hdr-btn:hover:not(:disabled),
.act-btn:hover {
  background: var(--el-fill-color-dark);
  color: var(--el-text-color-primary);
}
.act-btn.danger:hover {
  color: var(--el-color-danger);
}
.file-head {
  display: grid;
  align-items: center;
  gap: 6px;
  padding: 4px 8px;
  font-size: 11px;
  font-weight: 600;
  color: var(--el-text-color-secondary);
  background: var(--el-bg-color-overlay);
  border-block-end: 1px solid var(--el-border-color-lighter);
  overflow-y: auto;
  scrollbar-gutter: stable;
  scrollbar-width: thin;
  flex-shrink: 0;
}
.local-grid {
  grid-template-columns: 20px minmax(0, 1fr) 72px 118px;
}
.remote-grid {
  grid-template-columns: 20px minmax(0, 1fr) 72px 74px 118px;
}
.sortable {
  cursor: pointer;
  user-select: none;
}
.sortable:hover {
  color: var(--el-color-primary);
}
.file-list {
  flex: 1 1 0;
  min-block-size: 0;
  overflow-y: auto;
  overflow-x: hidden;
  scrollbar-gutter: stable;
  overscroll-behavior: contain;
  scrollbar-width: thin;
  scrollbar-color: rgba(144, 147, 153, 0.45) transparent;
  font-size: 12px;
}
.file-row {
  position: relative;
  display: grid;
  align-items: center;
  gap: 6px;
  padding: 3px 8px;
  block-size: 26px;
  box-sizing: border-box;
}
.file-row:hover {
  background: var(--el-fill-color-light);
}
.file-row.checked {
  background: var(--el-color-primary-light-9);
}
.f-name {
  display: flex;
  align-items: center;
  gap: 6px;
  min-inline-size: 0;
}
.f-ico {
  flex-shrink: 0;
  color: var(--el-text-color-secondary);
}
.f-ico.dir {
  color: #e3b341;
}
.truncate {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.col-r {
  text-align: end;
}
.dim {
  font-size: 11px;
  color: var(--el-text-color-secondary);
}
.perms-link {
  font-size: 11px;
  color: var(--el-color-primary);
  cursor: pointer;
}
.perms-link:hover {
  text-decoration: underline;
}
.row-acts {
  position: absolute;
  inset-inline-end: 6px;
  inset-block: 2px;
  display: inline-flex;
  align-items: center;
  gap: 2px;
  padding-inline: 4px;
  border-radius: 4px;
  background: var(--el-bg-color-overlay);
  box-shadow: -8px 0 10px var(--el-bg-color-overlay);
  opacity: 0;
  pointer-events: none;
}
.file-row:hover .row-acts {
  opacity: 1;
  pointer-events: auto;
}
.empty-hint {
  padding: 28px 16px;
  text-align: center;
  font-size: 12px;
  color: var(--el-text-color-secondary);
}
.mono {
  font-family: var(--font-mono);
}
.xfer-drawer {
  border-block-start: 1px solid var(--el-border-color-lighter);
  background: var(--el-bg-color);
  flex-shrink: 0;
}
.xfer-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 2px 10px;
  font-size: 11px;
  color: var(--el-text-color-secondary);
  background: var(--el-fill-color-lighter);
  cursor: pointer;
  user-select: none;
}
.xfer-list {
  max-block-size: 120px;
  overflow-y: auto;
  padding: 4px 10px;
  font-size: 11px;
}
.xfer-row {
  display: flex;
  align-items: center;
  gap: 10px;
  padding-block: 2px;
}
.xfer-dir {
  font-weight: 700;
  flex: 0 0 36px;
}
.xfer-dir.upload {
  color: #58a6ff;
}
.xfer-dir.download {
  color: #7ee787;
}
.xfer-name {
  flex: 1 1 0;
  min-inline-size: 0;
}
.err-msg {
  color: var(--el-color-danger);
}
</style>

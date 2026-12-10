<script setup lang="ts">
import { onMounted, onUnmounted, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { usePanelMessage } from '@renderer/composables/panelOverlays'
import { Folder, FolderOpened } from '@element-plus/icons-vue'
import type { TransferInfo } from '../../../shared/types'
import { useTabStore } from '@renderer/stores/tabs'

const ElMessage = usePanelMessage()
const { t } = useI18n()

const props = defineProps<{ panelId: string }>()
const tabStore = useTabStore()


const port = ref(69)
const root = ref('')
/** 绑定的本机 IP（0.0.0.0 = 全部网卡） */
const address = ref('0.0.0.0')
const ipOptions = ref<Array<{ address: string; name: string }>>([])
const running = ref(false)
const starting = ref(false)
const firewallStatus = ref<{ supported: boolean; blocked: boolean; allowed: boolean }>({
  supported: false,
  blocked: false,
  allowed: false
})
const allowingFirewall = ref(false)
const logs = ref<{ line: string; time: number }[]>([])
const transfers = ref<TransferInfo[]>([])

/** 标签页随端口与绑定 IP 命名，便于多个 TFTP 实例区分 */
watch(
  [port, address],
  () => {
    tabStore.rename(props.panelId, `TFTP:${address.value}:${port.value}`)
  },
  { immediate: true }
)

let dirPickedUnsub: (() => void) | null = null

onMounted(async () => {
  dirPickedUnsub = window.api.on('tftp', props.panelId, 'dir-picked', (payload) => {
    const picked = (payload as { root?: string })?.root
    if (picked) {
      root.value = picked
      persistConfig()
    }
  })
  // 读取上次使用的端口/根目录/绑定 IP（无保存记录时服务端返回默认值）
  const res = (await window.api.invoke('tftp', 'config:get', props.panelId)) as {
    port: number
    root: string
    address?: string
    running?: boolean
  }
  if (Number.isFinite(res.port) && res.port >= 1 && res.port <= 65535) port.value = res.port
  root.value = res.root
  if (res.address) address.value = res.address
  if (res.running) {
    running.value = true
    bindServerEvents()
  }
  // 本机 IPv4 列表（选择监听网卡用）；顺带校验持久化的绑定 IP 是否仍有效
  await refreshIps()
  await refreshFirewallStatus()
})

/** 端口+根目录+绑定 IP 持久化：启动成功与选择目录时各回写一次 */
function persistConfig(): void {
  void window.api
    .invoke('tftp', 'config:set', props.panelId, {
      port: port.value,
      root: root.value,
      address: address.value
    })
    .catch(() => {})
}

function fmtBytes(n: number): string {
  if (n >= 1048576) return `${(n / 1048576).toFixed(1)} MB`
  if (n >= 1024) return `${(n / 1024).toFixed(1)} KB`
  return `${n} B`
}

function upsertTransfer(info: TransferInfo): void {
  const existing = transfers.value.find((item) => item.id === info.id)
  if (existing) {
    Object.assign(existing, info, { startedAt: existing.startedAt })
  } else {
    transfers.value.unshift({ ...info })
    if (transfers.value.length > 50) {
      transfers.value.pop()
    }
  }
}

let unsubList: Array<() => void> = []

function bindServerEvents(): void {
  unsubList.forEach((u) => u())
  unsubList = [
    window.api.on('tftp', props.panelId, 'log', (payload) => {
      logs.value.unshift(payload as { line: string; time: number })
      if (logs.value.length > 200) logs.value.pop()
    }),
    window.api.on('tftp', props.panelId, 'transfer', (payload) => {
      upsertTransfer(payload as TransferInfo)
    })
  ]
}

async function refreshFirewallStatus(): Promise<void> {
  try {
    const st = (await window.api.invoke('tftp', 'firewall:status', props.panelId)) as {
      supported?: boolean
      blocked?: boolean
      allowed?: boolean
    }
    firewallStatus.value = {
      supported: Boolean(st?.supported),
      blocked: Boolean(st?.blocked),
      allowed: Boolean(st?.allowed)
    }
  } catch {
    /* ignore */
  }
}

async function allowFirewall(): Promise<void> {
  allowingFirewall.value = true
  try {
    const res = (await window.api.invoke('tftp', 'firewall:allow', props.panelId)) as {
      ok?: boolean
      error?: string
      status?: { supported?: boolean; blocked?: boolean; allowed?: boolean }
    }
    if (res?.ok) {
      if (res.status) {
        firewallStatus.value = {
          supported: Boolean(res.status.supported),
          blocked: Boolean(res.status.blocked),
          allowed: Boolean(res.status.allowed)
        }
      } else {
        await refreshFirewallStatus()
      }
      ElMessage.success(t('tftp.firewallAllowOk'))
    } else {
      ElMessage.error(t('tftp.firewallAllowFailed', { error: res?.error ?? '' }))
    }
  } finally {
    allowingFirewall.value = false
  }
}

/** 拉取本机 IPv4 列表；校验当前绑定 IP 是否仍存在（网卡可能已消失），不存在回落 0.0.0.0 */
async function refreshIps(): Promise<void> {
  const ips = (await window.api.invoke('tftp', 'list-ips', props.panelId)) as {
    ips: Array<{ address: string; name: string }>
  }
  ipOptions.value = ips.ips ?? []
  if (address.value !== '0.0.0.0' && !ipOptions.value.some((ip) => ip.address === address.value)) {
    address.value = '0.0.0.0'
    ElMessage.warning(t('tftp.ipFallback'))
  }
}

async function startServer(): Promise<void> {
  starting.value = true
  // 启动前刷新网卡列表并校验绑定 IP（持久化的 IP 可能因 VPN 断开/换网卡而失效）
  await refreshIps()
  bindServerEvents()
  const res = (await window.api.invoke('tftp', 'start', props.panelId, {
    port: port.value,
    root: root.value,
    address: address.value
  })) as { ok: boolean; error?: string; address?: string }
  starting.value = false
  if (res.ok) {
    running.value = true
    persistConfig()
    const shown = res.address ?? address.value
    ElMessage.success(t('tftp.startedMsg', { address: shown, port: port.value }))
    void refreshFirewallStatus()
  } else {
    ElMessage.error(t('tftp.startFailed', { error: res.error ?? '' }))
  }
}

async function stopServer(): Promise<void> {
  await window.api.invoke('tftp', 'stop', props.panelId)
  running.value = false
  ElMessage.info(t('tftp.stoppedMsg'))
}

async function pickDir(): Promise<void> {
  const res = (await window.api.invoke('tftp', 'pick-dir', props.panelId)) as {
    ok?: boolean
    root?: string
    dir?: string
  } | null
  const picked = res?.root ?? res?.dir
  if (res?.ok && picked && picked !== root.value) {
    root.value = picked
    persistConfig()
  }
}

function openDir(): void {
  void window.api.invoke('tftp', 'open-dir', props.panelId, { root: root.value })
}

/** 复制服务器地址到剪贴板（点击 IP 标签） */
function copyIp(text: string): void {
  void window.api.win.writeClipboard(text).then(() => ElMessage.success(t('tftp.copied', { text })))
}

onUnmounted(() => {
  dirPickedUnsub?.()
  dirPickedUnsub = null
  unsubList.forEach((u) => u())
  window.api.invoke('tftp', 'dispose', props.panelId).catch(() => {})
})
</script>

<template>
  <div class="panel converter-page">
    <header class="converter-head">
      <div>
        <h1>{{ t('tftp.title') }}</h1>
        <p>{{ t('tftp.subtitle') }}</p>
      </div>
    </header>
    <!-- 配置区 -->
    <div class="panel-section">
      <h3>{{ t('tftp.serverConfig') }}</h3>
      <div class="panel-row">
        <span class="lbl">{{ t('tftp.port') }}</span>
        <el-input-number v-model="port" :min="1" :max="65535" :disabled="running" size="small" />
        <span class="lbl">{{ t('tftp.localIp') }}</span>
        <el-select v-model="address" :disabled="running" size="small" style="width: 210px">
          <el-option value="0.0.0.0" :label="t('tftp.allInterfaces')" />
          <el-option
            v-for="ip in ipOptions"
            :key="ip.address"
            :value="ip.address"
            :label="`${ip.address} (${ip.name})`"
          />
        </el-select>
        <span class="lbl">{{ t('tftp.rootDir') }}</span>
        <el-input
          v-model="root"
          size="small"
          style="width: 320px"
          :disabled="running"
          :placeholder="t('tftp.rootPlaceholder')"
        />
        <el-button size="small" :icon="Folder" :disabled="running" @click="pickDir">
          {{ t('tftp.pickDir') }}
        </el-button>
        <el-button size="small" :icon="FolderOpened" @click="openDir">{{ t('tftp.openDir') }}</el-button>
        <el-button
          v-if="!running"
          type="primary"
          size="small"
          :loading="starting"
          @click="startServer"
        >
          {{ t('tftp.start') }}
        </el-button>
        <el-button v-else type="danger" size="small" @click="stopServer">{{ t('tftp.stop') }}</el-button>
        <el-tag size="small" :type="running ? 'success' : 'info'">
          {{ running ? t('tftp.runningStatus', { address, port }) : t('tftp.stopped') }}
        </el-tag>
      </div>
      <!-- 运行中提示设备端可用的服务器地址（绑定全部网卡时列出每个 IP） -->
      <div v-if="running" class="server-ip-row">
        <template v-if="address === '0.0.0.0'">
          {{ t('tftp.deviceServerAddress') }}
          <el-tag
            v-for="ip in ipOptions"
            :key="ip.address"
            size="small"
            class="ip-tag"
            :title="t('tftp.clickToCopy')"
            @click="copyIp(`${ip.address}:${port}`)"
          >
            {{ ip.address }}:{{ port }}
          </el-tag>
          <span v-if="ipOptions.length === 0" class="ip-none">{{ t('tftp.noInterfaces') }}</span>
        </template>
        <template v-else>
          {{ t('tftp.deviceServerAddress') }}
          <el-tag size="small" class="ip-tag" :title="t('tftp.clickToCopy')" @click="copyIp(`${address}:${port}`)">
            {{ address }}:{{ port }}
          </el-tag>
        </template>
      </div>
      <el-alert
        :type="firewallStatus.blocked ? 'warning' : firewallStatus.supported && firewallStatus.allowed ? 'success' : 'info'"
        :closable="false"
        class="fw-alert"
        :title="
          firewallStatus.blocked
            ? t('tftp.firewallBlockedTitle')
            : firewallStatus.supported && firewallStatus.allowed
              ? t('tftp.firewallAllowedTitle')
              : t('tftp.firewallTitle')
        "
      >
        <div class="fw-alert-body">
          <span>{{ firewallStatus.blocked ? t('tftp.firewallBlockedDesc') : t('tftp.firewallHint') }}</span>
          <el-button
            v-if="firewallStatus.supported && (!firewallStatus.allowed || firewallStatus.blocked)"
            size="small"
            :type="firewallStatus.blocked ? 'warning' : 'primary'"
            :loading="allowingFirewall"
            @click="allowFirewall"
          >
            {{ t('tftp.allowFirewall') }}
          </el-button>
        </div>
      </el-alert>
    </div>

    <!-- 传输列表 -->
    <div class="panel-section">
      <h3>{{ t('tftp.transfers') }}</h3>
      <el-table :data="transfers" height="240" size="small" style="width: 100%">
        <el-table-column :label="t('tftp.direction')" width="110">
          <template #default="{ row }">
            <el-tag size="small" :type="row.dir === 'rrq' ? 'primary' : 'warning'">
              {{ row.dir === 'rrq' ? t('tftp.deviceDownload') : t('tftp.deviceUpload') }}
            </el-tag>
          </template>
        </el-table-column>
        <el-table-column prop="filename" :label="t('tftp.file')" min-width="160" show-overflow-tooltip />
        <el-table-column prop="peer" :label="t('tftp.client')" width="140" />
        <el-table-column :label="t('tftp.progress')" width="180">
          <template #default="{ row }">
            <el-progress
              v-if="row.totalBytes > 0"
              :percentage="Math.min(100, Math.round((row.transferred / row.totalBytes) * 100))"
              :status="row.done ? (row.ok ? 'success' : 'exception') : undefined"
            />
            <span v-else>{{ row.done ? (row.ok ? t('tftp.done') : t('tftp.failed')) : t('tftp.transferring') }}</span>
          </template>
        </el-table-column>
        <el-table-column :label="t('tftp.transferred')" width="110">
          <template #default="{ row }">{{ fmtBytes(row.transferred) }}</template>
        </el-table-column>
        <el-table-column :label="t('tftp.status')" width="130">
          <template #default="{ row }">
            <el-tag v-if="!row.done" size="small">{{ t('tftp.inProgress') }}</el-tag>
            <el-tag v-else-if="row.ok" size="small" type="success">{{ t('tftp.done') }}</el-tag>
            <el-tooltip v-else :content="row.error ?? ''">
              <el-tag size="small" type="danger">{{ t('tftp.failed') }}</el-tag>
            </el-tooltip>
          </template>
        </el-table-column>
      </el-table>
    </div>

    <!-- 日志 -->
    <div class="panel-section">
      <h3>{{ t('tftp.logs') }}</h3>
      <div class="log-box mono">
        <div v-for="(log, i) in logs" :key="i" class="log-line">
          <span class="log-time">{{ new Date(log.time).toLocaleTimeString() }}</span>
          {{ log.line }}
        </div>
        <div v-if="logs.length === 0" class="log-empty">{{ t('tftp.noLogs') }}</div>
      </div>
    </div>
  </div>
</template>

<style scoped>
.mono {
  font-family: var(--font-mono);
}

.lbl {
  font-size: 12px;
  color: var(--el-text-color-secondary);
}

.fw-alert {
  margin-top: 12px;
}

.fw-alert-body {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  flex-wrap: wrap;
}

.server-ip-row {
  margin-top: 12px;
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 8px;
  font-size: 12px;
  color: var(--el-text-color-regular);
}

.ip-tag {
  cursor: pointer;
}

.log-box {
  height: 180px;
  overflow-y: auto;
  background: var(--el-fill-color-darker);
  border: 1px solid var(--el-border-color-lighter);
  border-radius: 6px;
  padding: 8px 10px;
  font-size: 12px;
}

.log-line {
  line-height: 1.7;
  word-break: break-all;
}

.log-time {
  color: var(--el-text-color-secondary);
  margin-right: 8px;
}

.log-empty {
  color: var(--el-text-color-secondary);
}
</style>

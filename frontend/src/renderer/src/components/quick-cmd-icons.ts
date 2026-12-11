import type { Component } from 'vue'
import {
  Aim,
  Bell,
  Box,
  CircleCheck,
  Clock,
  Compass,
  Connection,
  Cpu,
  DataLine,
  Delete,
  Document,
  Download,
  Flag,
  FolderOpened,
  Grid,
  Key,
  Lightning,
  Link,
  Lock,
  MagicStick,
  Monitor,
  Odometer,
  Operation,
  Promotion,
  Refresh,
  Search,
  Setting,
  Star,
  SwitchButton,
  Tickets,
  Timer,
  Tools,
  Upload,
  VideoPlay,
  View,
  Warning
} from '@element-plus/icons-vue'
import type { QuickCmd } from '../../../shared/term-macro'

export interface QuickCmdIconPreset {
  id: string
  label: string
  component: Component
  color: string
}

/** 36 个嵌入式 / 串口 / 运维高频内置快捷命令图标 */
export const QUICK_CMD_ICON_PRESETS: QuickCmdIconPreset[] = [
  { id: 'terminal', label: 'Terminal', component: Monitor, color: '#60a5fa' },
  { id: 'play', label: 'Run', component: VideoPlay, color: '#38bdf8' },
  { id: 'bolt', label: 'Macro', component: Lightning, color: '#a78bfa' },
  { id: 'power', label: 'Power / Reboot', component: SwitchButton, color: '#f87171' },
  { id: 'refresh', label: 'Reset / Refresh', component: Refresh, color: '#22d3ee' },
  { id: 'download', label: 'Flash / Download', component: Download, color: '#60a5fa' },
  { id: 'upload', label: 'Upload / Push', component: Upload, color: '#38bdf8' },
  { id: 'cpu', label: 'Chip / HEX', component: Cpu, color: '#f59e0b' },
  { id: 'connection', label: 'Connect', component: Connection, color: '#34d399' },
  { id: 'link', label: 'Link / Port', component: Link, color: '#2dd4bf' },
  { id: 'send', label: 'Send / Broadcast', component: Promotion, color: '#38bdf8' },
  { id: 'compass', label: 'Network / Route', component: Compass, color: '#22d3ee' },
  { id: 'document', label: 'Log / Doc', component: Document, color: '#94a3b8' },
  { id: 'tickets', label: 'Script / Queue', component: Tickets, color: '#818cf8' },
  { id: 'folder', label: 'Folder', component: FolderOpened, color: '#fbbf24' },
  { id: 'search', label: 'Query / Inspect', component: Search, color: '#60a5fa' },
  { id: 'view', label: 'Monitor / View', component: View, color: '#38bdf8' },
  { id: 'odometer', label: 'Perf / Gauge', component: Odometer, color: '#34d399' },
  { id: 'data-line', label: 'Wave / Trace', component: DataLine, color: '#22d3ee' },
  { id: 'setting', label: 'Config', component: Setting, color: '#94a3b8' },
  { id: 'tools', label: 'Debug / Tools', component: Tools, color: '#fb923c' },
  { id: 'operation', label: 'Control', component: Operation, color: '#818cf8' },
  { id: 'aim', label: 'Calibrate', component: Aim, color: '#fb7185' },
  { id: 'timer', label: 'Timer / Delay', component: Timer, color: '#f59e0b' },
  { id: 'clock', label: 'Clock / Sync', component: Clock, color: '#94a3b8' },
  { id: 'lock', label: 'Lock / Auth', component: Lock, color: '#fbbf24' },
  { id: 'key', label: 'Key / Login', component: Key, color: '#facc15' },
  { id: 'check', label: 'Self-test OK', component: CircleCheck, color: '#34d399' },
  { id: 'warning', label: 'Alert', component: Warning, color: '#f59e0b' },
  { id: 'delete', label: 'Clean / Erase', component: Delete, color: '#fb7185' },
  { id: 'magic', label: 'Plugin / Auto', component: MagicStick, color: '#c084fc' },
  { id: 'star', label: 'Favorite', component: Star, color: '#facc15' },
  { id: 'flag', label: 'Checkpoint', component: Flag, color: '#f87171' },
  { id: 'bell', label: 'Trigger / Bell', component: Bell, color: '#fb923c' },
  { id: 'box', label: 'Package / Firmware', component: Box, color: '#2dd4bf' },
  { id: 'grid', label: 'Register / Matrix', component: Grid, color: '#818cf8' }
]

const PRESET_MAP = new Map<string, QuickCmdIconPreset>(
  QUICK_CMD_ICON_PRESETS.map((item) => [item.id, item])
)

export type ResolvedQuickCmdIcon =
  | { kind: 'image'; src: string }
  | { kind: 'preset'; preset: QuickCmdIconPreset }

/** 按命令自身 icon 字段或老配置兜底规则解析渲染图标 */
export function resolveQuickCmdIcon(cmd: Pick<QuickCmd, 'icon' | 'steps'>): ResolvedQuickCmdIcon {
  const raw = (cmd.icon ?? '').trim()
  if (raw.startsWith('data:image/')) {
    return { kind: 'image', src: raw }
  }
  if (raw.startsWith('preset:')) {
    const found = PRESET_MAP.get(raw.slice(7))
    if (found) return { kind: 'preset', preset: found }
  }
  // 兼容无 icon 字段的老 JSON 配置：按步骤特征自动匹配默认图标
  const steps = cmd.steps ?? []
  if (steps.some((s) => s.type === 'plugin-action')) {
    return { kind: 'preset', preset: PRESET_MAP.get('magic')! }
  }
  if (steps.length > 1) {
    return { kind: 'preset', preset: PRESET_MAP.get('bolt')! }
  }
  const first = steps[0]
  if (first?.type === 'cmd' && first.mode === 'hex') {
    return { kind: 'preset', preset: PRESET_MAP.get('cpu')! }
  }
  return { kind: 'preset', preset: PRESET_MAP.get('terminal')! }
}

/** 将本地上传的图片 / SVG 安全栅格化并压缩为 48x48 PNG Data URL（通常 1~3 KB） */
export async function compressIconFileToDataUrl(file: File): Promise<string> {
  if (file.size > 2 * 1024 * 1024) {
    throw new Error('FILE_TOO_LARGE')
  }
  const blobUrl = URL.createObjectURL(file)
  try {
    const img = await new Promise<HTMLImageElement>((resolve, reject) => {
      const el = new Image()
      el.onload = () => resolve(el)
      el.onerror = () => reject(new Error('IMAGE_DECODE_FAILED'))
      el.src = blobUrl
    })
    const size = 48
    const canvas = document.createElement('canvas')
    canvas.width = size
    canvas.height = size
    const ctx = canvas.getContext('2d')
    if (!ctx) throw new Error('CANVAS_UNAVAILABLE')
    ctx.clearRect(0, 0, size, size)
    const w = img.naturalWidth || size
    const h = img.naturalHeight || size
    const scale = Math.min(size / w, size / h)
    const dw = Math.max(1, Math.round(w * scale))
    const dh = Math.max(1, Math.round(h * scale))
    const dx = Math.floor((size - dw) / 2)
    const dy = Math.floor((size - dh) / 2)
    ctx.drawImage(img, dx, dy, dw, dh)
    const dataUrl = canvas.toDataURL('image/png')
    if (dataUrl.length > 32_768) {
      throw new Error('RESULT_TOO_LARGE')
    }
    return dataUrl
  } finally {
    URL.revokeObjectURL(blobUrl)
  }
}

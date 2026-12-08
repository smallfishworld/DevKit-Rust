import '../../platform/tauri-bridge'
import { createApp, type Component } from 'vue'
import { createPinia } from 'pinia'
import ElementPlus from 'element-plus'
import {
  Aim,
  ArrowDown,
  ArrowLeft,
  ArrowRight,
  ArrowUp,
  Back,
  Box,
  Brush,
  Check,
  CircleClose,
  Clock,
  Close,
  Coin,
  Connection,
  CopyDocument,
  Cpu,
  Delete,
  Document,
  DocumentAdd,
  DocumentCopy,
  Download,
  Edit,
  EditPen,
  Failed,
  Files,
  Filter,
  Folder,
  FolderAdd,
  FolderOpened,
  FullScreen,
  House,
  Key,
  Link,
  Lock,
  MagicStick,
  Microphone,
  Minus,
  Monitor,
  Open,
  Operation,
  Plus,
  Pointer,
  Promotion,
  Refresh,
  RefreshRight,
  Remove,
  Right,
  Search,
  Setting,
  Sort,
  Star,
  StarFilled,
  Switch,
  SwitchButton,
  Timer,
  Top,
  TopRight,
  Unlock,
  Upload,
  UploadFilled,
  VideoCamera,
  VideoPause,
  VideoPlay,
  View
} from '@element-plus/icons-vue'
import 'element-plus/dist/index.css'
import 'element-plus/theme-chalk/dark/css-vars.css'
import App from './App.vue'
import './styles/global.css'
import { DEVKIT_TERMINAL_THEME, applyUiTheme } from './theme'
import { uiThemeFromTerminal } from '../../shared/theme'
import { installPanelOverlays } from './composables/panelOverlays'
import { i18n } from './i18n'
import { useLocaleStore } from './stores/locale'
import { useAppearanceStore } from './stores/appearance'

// 首屏先应用默认终端主题衍生的界面配色，随后 AppearanceStore 会同步恢复缓存主题并后台与配置对齐。
applyUiTheme(uiThemeFromTerminal(DEVKIT_TERMINAL_THEME))

// 仅按需注册项目实际用到的 64 个图标，避免把全量 293 个 SVG 图标打进首屏包并逐个注册
const USED_ICONS: Record<string, Component> = {
  Aim,
  ArrowDown,
  ArrowLeft,
  ArrowRight,
  ArrowUp,
  Back,
  Box,
  Brush,
  Check,
  CircleClose,
  Clock,
  Close,
  Coin,
  Connection,
  CopyDocument,
  Cpu,
  Delete,
  Document,
  DocumentAdd,
  DocumentCopy,
  Download,
  Edit,
  EditPen,
  Failed,
  Files,
  Filter,
  Folder,
  FolderAdd,
  FolderOpened,
  FullScreen,
  House,
  Key,
  Link,
  Lock,
  MagicStick,
  Microphone,
  Minus,
  Monitor,
  Open,
  Operation,
  Plus,
  Pointer,
  Promotion,
  Refresh,
  RefreshRight,
  Remove,
  Right,
  Search,
  Setting,
  Sort,
  Star,
  StarFilled,
  Switch,
  SwitchButton,
  Timer,
  Top,
  TopRight,
  Unlock,
  Upload,
  UploadFilled,
  VideoCamera,
  VideoPause,
  VideoPlay,
  View
}

function bootstrap(): void {
  const app = createApp(App)
  const pinia = createPinia()
  app.use(pinia)
  app.use(i18n)
  app.use(ElementPlus)
  installPanelOverlays(app)

  for (const [name, component] of Object.entries(USED_ICONS)) {
    app.component(name, component)
  }

  // 同步从 localStorage 恢复上次语言和外观配色，避免首屏挂载阻塞在 Rust IPC 往返上
  const localeStore = useLocaleStore(pinia)
  localeStore.bootstrapFromCache()
  useAppearanceStore(pinia)

  app.mount('#app')

  // 双 rAF 等待首帧布局与绘制提交后再显示主窗口，彻底消除 Windows 启动白屏闪烁
  requestAnimationFrame(() => {
    requestAnimationFrame(() => {
      window.api.win.showMain()
    })
  })

  // 后台与主进程配置对齐（不阻塞首屏渲染）
  void localeStore.init()
}

bootstrap()

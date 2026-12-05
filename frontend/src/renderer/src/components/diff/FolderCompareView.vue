<script setup lang="ts">
/**
 * 文件夹对比（对标 Beyond Compare 5）：
 * - Quick Tests（大小+时间戳+容差+时区忽略）与 Content Tests（流式二进制比对）可切换
 * - Favorites 快捷过滤栏（全部 / 差异 / 相同 / 非孤立 / 左较新 / 右较新）+ 扁平化视图（Flatten Folders）
 * - Sync 同步预设（Update Right/Left、Mirror Right/Left）+ 干跑预览确认弹窗
 * - 双击差异文件直达文本/十六进制对比；左右目录一键交换（Swap Sides）
 */
import { computed, onMounted, ref, shallowRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { usePanelMessage, usePanelMessageBox } from '@renderer/composables/panelOverlays'
import { FolderOpened } from '@element-plus/icons-vue'
import type {
  DiffEncoding,
  FolderCompareMode,
  FolderFavFilter,
  FolderScanRes,
  FolderSyncRes,
  SyncPlanItem,
  SyncPreset
} from '../../../../shared/diff'
import { buildSyncPlan } from '../../../../shared/folderSync'
import { ENCODINGS, useDiff } from '../../composables/useDiff'
import { useDropSides } from '../../composables/useDiffDrop'
import { buildTree, countDescendants, flattenTree, type FolderNode } from './folderAlign'

const ElMessage = usePanelMessage()
const ElMessageBox = usePanelMessageBox()
const { t } = useI18n()

const emit = defineEmits<{
  (e: 'compareFile', left: string, right: string, hex: boolean): void
  (e: 'updateTitle', title: string): void
}>()

const { pickDir, readFile, scanFolder, syncFolder, statPath } = useDiff()

const props = defineProps<{
  /** 面板级拖入的目录（seq 递增防同路径不触发） */
  pending?: { left: string; right: string; seq: number } | null
}>()

const enc = ref<DiffEncoding>('auto')
const compareMode = ref<FolderCompareMode>('content')
const timeToleranceSec = ref(2)
const ignoreTimezone = ref(false)
const leftDir = ref('')
const rightDir = ref('')
const extIgnore = ref('')
const ignoreCase = ref(false)
const favFilter = ref<FolderFavFilter>('all')
const flattenFolders = ref(false)
const res = shallowRef<FolderScanRes | null>(null)
const busy = ref(false)

// ---------- 树 ----------
const collapsed = ref(new Set<string>())
const tree = computed<FolderNode[]>(() => (res.value?.ok ? buildTree(res.value.entries) : []))
const shown = computed<FolderNode[]>(() =>
  flattenTree(tree.value, collapsed.value, favFilter.value, flattenFolders.value)
)

function toggleCollapse(node: FolderNode): void {
  const next = new Set(collapsed.value)
  if (next.has(node.key)) next.delete(node.key)
  else next.add(node.key)
  collapsed.value = next
}

function fmtSize(sz?: number): string {
  if (sz === undefined || sz < 0) return ''
  if (sz < 1024) return `${sz} B`
  if (sz < 1024 * 1024) return `${(sz / 1024).toFixed(1)} KB`
  return `${(sz / (1024 * 1024)).toFixed(1)} MB`
}

function midCue(node: FolderNode): string {
  if (node.isDir) return ''
  if (node.status === 'identical') return '='
  if (node.status === 'only-left') return '→'
  if (node.status === 'only-right') return '←'
  if (node.status === 'differ') {
    const l = node.entry?.left?.mtimeMs ?? 0
    const r = node.entry?.right?.mtimeMs ?? 0
    if (l > r) return '≠▸'
    if (r > l) return '◂≠'
    return '≠'
  }
  return ''
}

// ---------- 勾选批量同步 ----------
const selected = ref(new Set<string>())
const SYNCABLE: string[] = ['differ', 'only-left', 'only-right']

function checkable(node: FolderNode): boolean {
  return !node.isDir && SYNCABLE.includes(node.status)
}

const nodeByRel = computed<Map<string, FolderNode>>(() => {
  const m = new Map<string, FolderNode>()
  const walk = (list: FolderNode[]): void => {
    for (const n of list) {
      m.set(n.key, n)
      if (n.children) walk(n.children)
    }
  }
  walk(tree.value)
  return m
})

function toggleSel(node: FolderNode): void {
  const next = new Set(selected.value)
  if (next.has(node.key)) next.delete(node.key)
  else next.add(node.key)
  selected.value = next
}

function selectAllDiff(): void {
  const next = new Set<string>()
  for (const n of nodeByRel.value.values()) {
    if (checkable(n)) next.add(n.key)
  }
  selected.value = next
}
function clearSel(): void {
  selected.value = new Set()
}

// ---------- Sync 预设 & 干跑预览向导 ----------
const syncPreset = ref<SyncPreset>('update-right')
const syncPreviewOpen = ref(false)
const syncPlan = ref<SyncPlanItem[]>([])

function openSyncPreview(): void {
  if (!res.value?.ok) return
  syncPlan.value = buildSyncPlan(res.value.entries, syncPreset.value)
  syncPreviewOpen.value = true
}

const syncPlanCopyCount = computed(() => syncPlan.value.filter((x) => x.op === 'copy').length)
const syncPlanDelCount = computed(() => syncPlan.value.filter((x) => x.op === 'delete').length)

async function executeSyncPlan(): Promise<void> {
  if (!syncPlan.value.length) {
    syncPreviewOpen.value = false
    return
  }
  busy.value = true
  const failures: { rel: string; error?: string }[] = []
  try {
    for (const item of syncPlan.value) {
      const ret = (await syncFolder({
        dir: item.dir,
        rel: item.rel,
        op: item.op,
        left: leftDir.value,
        right: rightDir.value
      })) as FolderSyncRes
      if (!ret.ok) failures.push({ rel: item.rel, error: ret.error })
    }
  } finally {
    busy.value = false
    syncPreviewOpen.value = false
  }
  if (failures.length) {
    ElMessage.warning(
      t('diffUi.batchPartial', {
        ok: syncPlan.value.length - failures.length,
        fail: failures.length,
        first: failures[0].rel,
        err: failures[0].error ? ` (${failures[0].error})` : '',
        more: failures.length > 1 ? t('diffUi.batchMore') : ''
      })
    )
  } else {
    ElMessage.success(t('diffUi.syncDone', { count: syncPlan.value.length }))
  }
  await run()
}

/** 批量同步 */
async function batchSync(dir: 'left-to-right' | 'right-to-left', op: 'copy' | 'delete'): Promise<void> {
  const nodes = [...selected.value].map((k) => nodeByRel.value.get(k)).filter(Boolean) as FolderNode[]
  if (!nodes.length) return
  const sourceIsLeft = dir === 'left-to-right'
  const items = nodes.filter((n) => {
    const hasLeft = n.status === 'differ' || n.status === 'only-left'
    const hasRight = n.status === 'differ' || n.status === 'only-right'
    if (op === 'copy') return sourceIsLeft ? hasLeft : hasRight
    return sourceIsLeft ? hasRight : hasLeft
  })
  if (!items.length) {
    ElMessage.info(t('diffUi.notApplicableBatch'))
    return
  }
  const sideName = dir === 'left-to-right' ? t('diffUi.rightSide') : t('diffUi.leftSide')
  const verb = op === 'copy' ? t('diffUi.copyToSide', { side: sideName }) : t('diffUi.deleteSideCopy', { side: sideName })
  let ok = false
  try {
    await ElMessageBox.confirm(t('diffUi.batchConfirm', { verb, count: items.length }), t('diffUi.batchTitle'), {
      type: 'warning',
      confirmButtonText: t('diffUi.execute')
    })
    ok = true
  } catch {
    ok = false
  }
  if (!ok) return
  busy.value = true
  const failures: { rel: string; error?: string }[] = []
  try {
    for (const n of items) {
      const ret = (await syncFolder({
        dir,
        rel: n.key,
        op,
        left: leftDir.value,
        right: rightDir.value
      })) as FolderSyncRes
      if (!ret.ok) failures.push({ rel: n.key, error: ret.error })
    }
  } finally {
    busy.value = false
  }
  if (failures.length) {
    ElMessage.warning(
      t('diffUi.batchPartial', {
        ok: items.length - failures.length,
        fail: failures.length,
        first: failures[0].rel,
        err: failures[0].error ? ` (${failures[0].error})` : '',
        more: failures.length > 1 ? t('diffUi.batchMore') : ''
      })
    )
  } else {
    ElMessage.success(t('diffUi.batchDone', { verb, count: items.length }))
  }
  selected.value = new Set()
  await run()
}

// ---------- 单项操作 ----------
async function syncEntry(
  node: FolderNode,
  dir: 'left-to-right' | 'right-to-left',
  op: 'copy' | 'delete'
): Promise<void> {
  const sideName = dir === 'left-to-right' ? t('diffUi.rightSide') : t('diffUi.leftSide')
  const verb = op === 'copy' ? t('diffUi.copyToSide', { side: sideName }) : t('diffUi.deleteSideCopy', { side: sideName })
  let ok = false
  try {
    await ElMessageBox.confirm(t('diffUi.singleConfirm', { verb, name: node.name }), t('diffUi.confirmAction'), {
      type: 'warning',
      confirmButtonText: t('diffUi.execute')
    })
    ok = true
  } catch {
    ok = false
  }
  if (!ok) return
  const ret = (await syncFolder({
    dir,
    rel: node.key,
    op,
    left: leftDir.value,
    right: rightDir.value
  })) as FolderSyncRes
  if (!ret.ok) {
    ElMessage.warning(t('diffUi.opFailed', { error: ret.error ?? '' }))
    return
  }
  ElMessage.success(t('diffUi.executed'))
  await run()
}

// ---------- 对比 / 扫描 ----------
async function compareEntry(node: FolderNode): Promise<void> {
  if (!node.entry || node.status !== 'differ') return
  const leftPath = joinPath(leftDir.value, node.key)
  const rightPath = joinPath(rightDir.value, node.key)
  const [l, r] = await Promise.all([
    readFile({ path: leftPath, encoding: enc.value }),
    readFile({ path: rightPath, encoding: enc.value })
  ])
  if (!l.ok || !r.ok) {
    ElMessage.warning(t('diffUi.readFileFailed'))
    return
  }
  const hex = l.kind === 'binary' || r.kind === 'binary'
  emit('compareFile', leftPath, rightPath, hex)
}

function joinPath(root: string, rel: string): string {
  return `${root}${root.endsWith('/') || root.endsWith('\\') ? '' : '/'}${rel.replace(/\\/g, '/')}`
}

function swapSides(): void {
  ;[leftDir.value, rightDir.value] = [rightDir.value, leftDir.value]
  if (leftDir.value && rightDir.value) void run()
}

// ---------- pending 消费 ----------
let lastSeq = -1
async function consumePending(): Promise<void> {
  const p = props.pending
  if (!p || p.seq === lastSeq) return
  lastSeq = p.seq
  if (p.left) leftDir.value = p.left
  if (p.right) rightDir.value = p.right
  if (leftDir.value && rightDir.value) await run()
  else if (leftDir.value || rightDir.value) ElMessage.info(t('diffUi.oneDirFilled'))
}
watch(
  () => props.pending,
  () => void consumePending()
)
onMounted(() => void consumePending())

async function pick(side: 'left' | 'right'): Promise<void> {
  const p = await pickDir(side === 'left' ? t('diffUi.pickLeftDir') : t('diffUi.pickRightDir'))
  if (!p.ok) return
  if (side === 'left') leftDir.value = p.path!
  else rightDir.value = p.path!
}

// ---------- 拖放目录 ----------
const { overLeft, overRight, onDragOver: onDropOver, onDragLeave, onDrop: onDropDirs } = useDropSides(
  async (side, paths) => {
    const st = await statPath(paths[0])
    if (!st.ok || !st.isDir) {
      ElMessage.warning(t('diffUi.dropDirsOnly'))
      return
    }
    if (side === 'left') leftDir.value = paths[0]
    else rightDir.value = paths[0]
    if (paths.length > 1) {
      const st2 = await statPath(paths[1])
      if (st2.ok && st2.isDir) {
        if (side === 'left') rightDir.value = paths[1]
        else leftDir.value = paths[1]
      }
    }
    await run()
  }
)

async function run(): Promise<void> {
  if (busy.value) return
  if (!leftDir.value || !rightDir.value) {
    ElMessage.info(t('diffUi.chooseBothDirsFirst'))
    return
  }
  busy.value = true
  try {
    res.value = await scanFolder({
      left: leftDir.value,
      right: rightDir.value,
      filter: {
        extIgnore: extIgnore.value.split(/[,，\s]+/).filter(Boolean),
        ignoreCase: ignoreCase.value,
        ignoreWhitespace: false,
        compareMode: compareMode.value,
        timeToleranceSec: timeToleranceSec.value,
        ignoreTimezone: ignoreTimezone.value
      }
    })
    collapsed.value = new Set()
    selected.value = new Set()
    emit('updateTitle', `${basename(leftDir.value)} ⇄ ${basename(rightDir.value)}`)
    if (!res.value.ok && res.value.error) ElMessage.warning(res.value.error)
  } catch (err) {
    ElMessage.warning(t('diffUi.scanFailed', { error: err instanceof Error ? err.message : String(err) }))
  } finally {
    busy.value = false
  }
}
</script>

<template>
  <div class="bc-folder-root">
    <div class="opts-row bc-toolbar">
      <el-select v-model="compareMode" size="small" style="width: 148px">
        <el-option value="content" :label="t('diffUi.folderModeContent')" />
        <el-option value="quick" :label="t('diffUi.folderModeQuick')" />
      </el-select>
      <template v-if="compareMode === 'quick'">
        <el-checkbox v-model="ignoreTimezone" size="small">{{ t('diffUi.ignoreTimezone') }}</el-checkbox>
      </template>
      <el-input
        v-model="extIgnore"
        size="small"
        :placeholder="t('diffUi.extIgnorePlaceholder')"
        style="width: 190px"
        clearable
      />
      <el-checkbox v-model="ignoreCase" size="small">{{ t('diffUi.ignoreCase') }}</el-checkbox>
      <el-checkbox v-model="flattenFolders" size="small">{{ t('diffUi.flattenFolders') }}</el-checkbox>
      <el-button type="primary" size="small" :loading="busy" @click="run">{{ t('diffUi.scan') }}</el-button>
      <template v-if="res?.ok">
        <el-divider direction="vertical" />
        <el-select v-model="syncPreset" size="small" style="width: 145px">
          <el-option value="update-right" :label="t('diffUi.presetUpdateRight')" />
          <el-option value="update-left" :label="t('diffUi.presetUpdateLeft')" />
          <el-option value="mirror-right" :label="t('diffUi.presetMirrorRight')" />
          <el-option value="mirror-left" :label="t('diffUi.presetMirrorLeft')" />
        </el-select>
        <el-button size="small" type="warning" plain @click="openSyncPreview">{{ t('diffUi.syncPreviewBtn') }}</el-button>
      </template>
    </div>

    <!-- Beyond Compare Favorites 快捷过滤栏 -->
    <div v-if="res?.ok" class="fav-row">
      <el-radio-group v-model="favFilter" size="small">
        <el-radio-button value="all">{{ t('diffUi.favAll') }}</el-radio-button>
        <el-radio-button value="diffs">{{ t('diffUi.favDiffs') }}</el-radio-button>
        <el-radio-button value="same">{{ t('diffUi.favSame') }}</el-radio-button>
        <el-radio-button value="no-orphans">{{ t('diffUi.favNoOrphans') }}</el-radio-button>
        <el-radio-button value="left-newer">{{ t('diffUi.favLeftNewer') }}</el-radio-button>
        <el-radio-button value="right-newer">{{ t('diffUi.favRightNewer') }}</el-radio-button>
      </el-radio-group>
      <span class="batch-bar">
        <el-button size="small" text @click="selectAllDiff">{{ t('diffUi.selectAllDiff') }}</el-button>
        <el-button v-if="selected.size > 0" size="small" text @click="clearSel">{{ t('diffUi.clearSelection') }}</el-button>
        <template v-if="selected.size > 0">
          <el-button size="small" type="primary" @click="batchSync('left-to-right', 'copy')">{{ t('diffUi.copyToRightCount', { count: selected.size }) }}</el-button>
          <el-button size="small" type="primary" @click="batchSync('right-to-left', 'copy')">{{ t('diffUi.copyToLeftCount', { count: selected.size }) }}</el-button>
          <el-button size="small" type="danger" plain @click="batchSync('right-to-left', 'delete')">{{ t('diffUi.deleteLeftCount', { count: selected.size }) }}</el-button>
          <el-button size="small" type="danger" plain @click="batchSync('left-to-right', 'delete')">{{ t('diffUi.deleteRightCount', { count: selected.size }) }}</el-button>
        </template>
      </span>
    </div>

    <!-- 一体化分栏目录路径头（紧贴目录树正上方，共享同一垂直中线） -->
    <div class="path-row bc-folder-headers">
      <span class="hdr-side-cap" />
      <div class="pane-hdr" :class="{ 'drop-over': overLeft }">
        <span class="pane-badge">L</span>
        <el-input
          v-model="leftDir"
          size="small"
          class="path-input"
          :placeholder="t('diffUi.leftDirPlaceholder')"
          clearable
          @dragover="onDropOver('left', $event)"
          @dragleave="onDragLeave('left')"
          @drop="onDropDirs('left', $event)"
        />
        <button class="hdr-ico-btn" :title="t('diffUi.pickLeftDir')" @click="pick('left')">
          <el-icon><FolderOpened /></el-icon>
        </button>
      </div>
      <span class="hdr-gap-cap">
        <button class="swap-btn" :title="t('diffUi.swapSides')" @click="swapSides">⇄</button>
      </span>
      <div class="pane-hdr" :class="{ 'drop-over': overRight }">
        <span class="pane-badge">R</span>
        <el-input
          v-model="rightDir"
          size="small"
          class="path-input"
          :placeholder="t('diffUi.rightDirPlaceholder')"
          clearable
          @dragover="onDropOver('right', $event)"
          @dragleave="onDragLeave('right')"
          @drop="onDropDirs('right', $event)"
        />
        <button class="hdr-ico-btn" :title="t('diffUi.pickRightDir')" @click="pick('right')">
          <el-icon><FolderOpened /></el-icon>
        </button>
      </div>
      <span class="hdr-side-cap" />
    </div>

    <div v-if="res?.ok" class="stats-row">
      <el-tag v-if="res.counts.differ + res.counts['only-left'] + res.counts['only-right'] === 0 && res.counts.identical > 0" type="success" size="small">{{ t('diffUi.foldersIdentical') }}</el-tag>
      <template v-else>
        <el-tag type="danger" size="small">{{ t('diffUi.statDiffer', { count: res.counts.differ }) }}</el-tag>
        <el-tag size="small" style="color: var(--dk-st-only-left)">{{ t('diffUi.statOnlyLeft', { count: res.counts['only-left'] }) }}</el-tag>
        <el-tag size="small" style="color: var(--dk-st-only-right)">{{ t('diffUi.statOnlyRight', { count: res.counts['only-right'] }) }}</el-tag>
        <el-tag type="success" size="small">{{ t('diffUi.statIdentical', { count: res.counts.identical }) }}</el-tag>
        <el-tag v-if="res.counts.ignored" type="info" size="small" effect="plain">{{ t('diffUi.statIgnored', { count: res.counts.ignored }) }}</el-tag>
      </template>
    </div>

    <div v-if="res?.ok" class="folder-box">
      <div class="frow fhead">
        <span class="cb-spacer" />
        <span class="f-name">{{ basename(leftDir) || t('diffUi.leftFallback') }}</span>
        <span class="f-mid" />
        <span class="f-name">{{ basename(rightDir) || t('diffUi.rightSide') }}</span>
        <span class="f-ops" />
      </div>
      <div
        v-for="node in shown"
        :key="node.key"
        class="frow"
        :class="['st-' + node.status, node.isDir ? 'isdir' : '', selected.has(node.key) ? 'checked' : '']"
        @dblclick="!node.isDir && node.status === 'differ' && compareEntry(node)"
      >
        <span class="f-cb">
          <el-checkbox
            v-if="checkable(node)"
            :model-value="selected.has(node.key)"
            @change="toggleSel(node)"
          />
          <span v-else class="cb-spacer" />
        </span>
        <span
          class="f-name f-left"
          :style="{ paddingLeft: node.depth * 16 + 'px' }"
          :class="{ 'name-click': node.isDir }"
          @click="node.isDir && toggleCollapse(node)"
        >
          <span v-if="node.isDir" class="dir-arrow">{{ collapsed.has(node.key) ? '▸' : '▾' }}</span>
          <template v-if="node.status !== 'only-right'">
            <span :class="{ 'mono-name': !node.isDir }">{{ node.name }}</span>
            <span v-if="!node.isDir && node.entry?.left" class="f-size">{{ fmtSize(node.entry.left.size) }}</span>
            <span v-if="node.isDir && collapsed.has(node.key)" class="dir-count">+{{ countDescendants(node) }}</span>
          </template>
          <span v-else class="side-absent">—</span>
        </span>
        <span class="f-mid">{{ midCue(node) }}</span>
        <span class="f-name f-right">
          <template v-if="node.status !== 'only-left'">
            <span :class="{ 'mono-name': !node.isDir }">{{ node.name }}</span>
            <span v-if="!node.isDir && node.entry?.right" class="f-size">{{ fmtSize(node.entry.right.size) }}</span>
          </template>
          <span v-else class="side-absent">—</span>
        </span>
        <span class="f-ops">
          <template v-if="!node.isDir && node.status !== 'ignored' && node.status !== 'identical'">
            <template v-if="node.status === 'differ' || node.status === 'only-left'">
              <el-button link size="small" @click.stop="syncEntry(node, 'left-to-right', 'copy')">{{ t('diffUi.toRight') }}</el-button>
            </template>
            <template v-if="node.status === 'differ' || node.status === 'only-right'">
              <el-button link size="small" @click.stop="syncEntry(node, 'right-to-left', 'copy')">{{ t('diffUi.toLeft') }}</el-button>
            </template>
            <template v-if="node.status === 'only-left'">
              <el-button link type="danger" size="small" @click.stop="syncEntry(node, 'right-to-left', 'delete')">{{ t('diffUi.delLeft') }}</el-button>
            </template>
            <template v-else-if="node.status === 'only-right'">
              <el-button link type="danger" size="small" @click.stop="syncEntry(node, 'left-to-right', 'delete')">{{ t('diffUi.delRight') }}</el-button>
            </template>
            <el-button v-if="node.status === 'differ'" link size="small" @click.stop="compareEntry(node)">{{ t('diffUi.compare') }}</el-button>
          </template>
        </span>
      </div>
      <div v-if="shown.length === 0" class="hint" style="padding: 8px">
        {{ favFilter !== 'all' ? t('diffUi.noFolderDiff') : t('diffUi.empty') }}
      </div>
    </div>

    <!-- Sync 干跑预览弹窗 -->
    <el-dialog v-model="syncPreviewOpen" :title="t('diffUi.syncPreviewTitle')" width="560px">
      <div v-if="syncPlan.length === 0" class="hint">{{ t('diffUi.syncPlanEmpty') }}</div>
      <template v-else>
        <div class="sync-summary">
          <el-tag type="primary" size="small">{{ t('diffUi.syncCopyCount', { count: syncPlanCopyCount }) }}</el-tag>
          <el-tag v-if="syncPlanDelCount" type="danger" size="small">{{ t('diffUi.syncDelCount', { count: syncPlanDelCount }) }}</el-tag>
        </div>
        <div class="sync-list mono-name">
          <div v-for="(item, idx) in syncPlan" :key="idx" class="sync-item">
            <span class="sync-badge" :class="item.op === 'delete' ? 'sb-del' : 'sb-cp'">
              {{ item.op === 'delete' ? 'DEL' : item.dir === 'left-to-right' ? 'L → R' : 'R → L' }}
            </span>
            <span class="sync-rel">{{ item.rel }}</span>
          </div>
        </div>
      </template>
      <template #footer>
        <el-button size="small" @click="syncPreviewOpen = false">{{ t('diffUi.alignCancel') }}</el-button>
        <el-button size="small" type="primary" :disabled="syncPlan.length === 0" :loading="busy" @click="executeSyncPlan">
          {{ t('diffUi.execute') }}
        </el-button>
      </template>
    </el-dialog>
  </div>
</template>

<script lang="ts">
function basename(p: string): string {
  if (!p) return ''
  const t = p.replace(/[\\/]+$/, '')
  return t.slice(Math.max(t.lastIndexOf('/'), t.lastIndexOf('\\')) + 1) || p
}
</script>

<style scoped>
.bc-folder-root {
  display: flex;
  flex-direction: column;
  height: 100%;
  min-height: 0;
  overflow: hidden;
}
.bc-toolbar {
  padding: 5px 8px;
  background: var(--el-fill-color-lighter);
  border-bottom: 1px solid var(--el-border-color-lighter);
  margin-bottom: 0 !important;
  flex-shrink: 0;
}
.opts-row,
.fav-row {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
  margin-bottom: 6px;
}
.fav-row {
  padding: 4px 8px;
  background: var(--el-bg-color);
  border-bottom: 1px solid var(--el-border-color-lighter);
  margin-bottom: 0;
  flex-shrink: 0;
}
.path-row {
  display: grid;
  grid-template-columns: 26px minmax(0, 1fr) 36px minmax(0, 1fr) 26px;
  align-items: stretch;
  gap: 6px;
  block-size: 30px;
  font-size: 12px;
  padding-inline: 8px;
  background: var(--el-fill-color-extra-light);
  border-block-end: 1px solid var(--el-border-color-lighter);
  overflow-y: auto;
  scrollbar-gutter: stable;
  scrollbar-width: thin;
  flex-shrink: 0;
}
.hdr-side-cap {
  display: block;
}
.hdr-gap-cap {
  display: flex;
  align-items: center;
  justify-content: center;
  background: var(--el-fill-color-lighter);
  border-inline: 1px solid var(--el-border-color-lighter);
  box-sizing: border-box;
}
.pane-hdr {
  display: flex;
  align-items: center;
  gap: 4px;
  min-inline-size: 0;
  padding-inline: 2px;
  transition: background-color 0.15s ease;
}
.pane-hdr:focus-within {
  background: var(--el-bg-color);
}
.pane-hdr.drop-over {
  background: var(--el-color-primary-light-9);
  box-shadow: inset 0 0 0 1px var(--el-color-primary);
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
  flex-shrink: 0;
}
.hdr-ico-btn:hover,
.swap-btn:hover {
  background: var(--el-fill-color-dark);
  color: var(--el-text-color-primary);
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
.mono-name {
  font-family: var(--font-mono);
}
.hint {
  font-size: 12px;
  color: var(--el-text-color-secondary);
}
.stats-row {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 4px 8px;
  margin: 0;
  background: var(--el-fill-color-darker);
  border-block-end: 1px solid var(--el-border-color-lighter);
  flex-wrap: wrap;
  flex-shrink: 0;
}
.batch-bar {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  margin-inline-start: auto;
}
.folder-box {
  flex: 1 1 0;
  min-block-size: 160px;
  background: var(--el-bg-color-page);
  font-size: 12px;
  overflow-y: auto;
  overflow-x: hidden;
  scrollbar-gutter: stable;
  overscroll-behavior: contain;
  scrollbar-width: thin;
  scrollbar-color: rgba(144, 147, 153, 0.45) transparent;
  color: var(--el-text-color-regular);
}
/* 对称五列：26px(勾选) | 1fr(左) | 36px(中缝状态) | 1fr(右) | 26px(右平衡留白)，悬停操作浮层不挤占右栏宽度 */
.frow {
  position: relative;
  display: grid;
  grid-template-columns: 26px minmax(0, 1fr) 36px minmax(0, 1fr) 26px;
  align-items: center;
  gap: 6px;
  padding-block: 3px;
  padding-inline: 8px;
}
.frow.fhead {
  position: sticky;
  inset-block-start: 0;
  background: var(--el-bg-color-overlay);
  z-index: 2;
  border-block-end: 1px solid var(--el-border-color-lighter);
  font-weight: 600;
  font-size: 12px;
  color: var(--el-text-color-secondary);
}
.frow:hover {
  background: var(--el-fill-color-light);
}
.frow.checked {
  background: var(--el-color-primary-light-9);
}
.f-cb {
  display: inline-flex;
  justify-content: center;
}
.cb-spacer {
  display: inline-block;
  inline-size: 14px;
}
.f-name {
  display: flex;
  align-items: center;
  gap: 6px;
  min-inline-size: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.f-size {
  margin-inline-start: auto;
  font-size: 11px;
  color: var(--el-text-color-placeholder);
  flex-shrink: 0;
}
.f-mid {
  text-align: center;
  font-size: 11px;
  color: var(--el-text-color-secondary);
  background: var(--el-fill-color-lighter);
  border-inline: 1px solid var(--el-border-color-lighter);
  user-select: none;
}
.f-right {
  padding-inline-start: 4px;
}
.name-click {
  cursor: pointer;
}
.dir-arrow {
  display: inline-block;
  inline-size: 12px;
  color: var(--el-text-color-secondary);
}
.dir-count {
  font-size: 12px;
  color: var(--el-text-color-secondary);
}
.side-absent {
  color: var(--el-text-color-placeholder);
}
.isdir .f-name {
  font-weight: 600;
}
.f-ops {
  position: absolute;
  inset-inline-end: 8px;
  inset-block: 1px;
  display: inline-flex;
  align-items: center;
  gap: 2px;
  padding-inline: 6px;
  border-radius: 4px;
  background: var(--el-bg-color-overlay);
  box-shadow: -8px 0 10px var(--el-bg-color-overlay);
  opacity: 0;
  pointer-events: none;
}
.frow:hover .f-ops {
  opacity: 1;
  pointer-events: auto;
}
.st-only-left .f-left:not(.side-absent),
.st-only-left .f-left .mono-name {
  color: var(--dk-st-only-left);
}
.st-only-right .f-right:not(.side-absent),
.st-only-right .f-right .mono-name {
  color: var(--dk-st-only-right);
}
.st-differ .f-name {
  color: var(--dk-st-differ);
}
.st-identical .f-name {
  color: var(--dk-st-identical);
}
.st-ignored .f-name {
  color: var(--dk-st-ignored);
  opacity: 0.75;
}
.st-dir .f-name {
  color: var(--dk-st-dir);
}
.sync-summary {
  display: flex;
  gap: 8px;
  margin-bottom: 10px;
}
.sync-list {
  max-height: 280px;
  overflow: auto;
  border: 1px solid var(--el-border-color-lighter);
  border-radius: 4px;
  padding: 6px;
  font-size: 12px;
}
.sync-item {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 2px 0;
}
.sync-badge {
  flex: 0 0 46px;
  text-align: center;
  font-size: 11px;
  border-radius: 3px;
  padding: 1px 4px;
}
.sb-cp {
  background: rgba(64, 158, 255, 0.16);
  color: var(--el-color-primary);
}
.sb-del {
  background: rgba(245, 108, 108, 0.16);
  color: var(--el-color-danger);
}
.sync-rel {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
</style>

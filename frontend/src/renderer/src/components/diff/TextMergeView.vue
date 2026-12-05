<script setup lang="ts">
/**
 * 三向文本合并视图（Clean-Room 对标 Beyond Compare Text Merge）：
 * - 上半区：左（Left）| 中（Base 祖先，可折叠隐藏）| 右（Right）三栏对照
 * - 冲突区块红标高亮，支持一键 Take Left / Take Right / Take Base / Take Both (L+R)
 * - 下半区：可自由编辑的输出（Output）窗格，支持按原编码保存至目标文件
 */
import { computed, ref, shallowRef } from 'vue'
import { useI18n } from 'vue-i18n'
import { usePanelMessage } from '@renderer/composables/panelOverlays'
import { FolderOpened } from '@element-plus/icons-vue'
import type { DiffEncoding } from '../../../../shared/diff'
import { buildMergedText, merge3, type MergeChoice, type MergeRegion } from '../../../../shared/merge3'
import { ENCODINGS, useDiff } from '../../composables/useDiff'

const ElMessage = usePanelMessage()
const { t } = useI18n()
const { pickFile, readFile, writeFile } = useDiff()

const enc = ref<DiffEncoding>('auto')
const leftPath = ref('')
const basePath = ref('')
const rightPath = ref('')
const outputPath = ref('')

const leftText = ref('')
const baseText = ref('')
const rightText = ref('')
const outputText = ref('')
const outputEnc = ref('utf8')
let outputEol = '\n'

const showCenter = ref(true)
const showInputs = ref(true)
const ignoreSpace = ref(false)
const ignoreCase = ref(false)
const regions = shallowRef<MergeRegion[]>([])
const merged = ref(false)

const unresolvedConflicts = computed(
  () => regions.value.filter((r) => r.kind === 'conflict' && r.choice === 'auto').length
)
const totalConflicts = computed(() => regions.value.filter((r) => r.kind === 'conflict').length)
const autoCount = computed(() =>
  regions.value.filter((r) => r.kind === 'left' || r.kind === 'right' || r.kind === 'both-same').length
)

async function openSide(side: 'left' | 'base' | 'right'): Promise<void> {
  const picked = await pickFile()
  if (!picked.ok || !picked.path) return
  const res = await readFile({ path: picked.path, encoding: enc.value })
  if (!res.ok) {
    ElMessage.warning(t('diffUi.readFailed', { error: res.error ?? '' }))
    return
  }
  const text = res.text ?? ''
  if (side === 'left') {
    leftPath.value = picked.path
    leftText.value = text
    if (!outputPath.value) {
      outputPath.value = picked.path
      outputEnc.value = res.encoding
      outputEol = text.includes('\r\n') ? '\r\n' : '\n'
    }
  } else if (side === 'base') {
    basePath.value = picked.path
    baseText.value = text
  } else {
    rightPath.value = picked.path
    rightText.value = text
  }
}

function runMerge(): void {
  const res = merge3(baseText.value, leftText.value, rightText.value, {
    ignoreSpace: ignoreSpace.value,
    ignoreCase: ignoreCase.value,
    algo: 'patience'
  })
  regions.value = res.regions
  outputText.value = buildMergedText(res.regions, outputEol)
  merged.value = true
  showInputs.value = false
}

function setChoice(id: number, choice: MergeChoice): void {
  regions.value = regions.value.map((r) => (r.id === id ? { ...r, choice } : r))
  outputText.value = buildMergedText(regions.value, outputEol)
}

function resolveAll(choice: 'left' | 'right'): void {
  regions.value = regions.value.map((r) => (r.kind === 'conflict' ? { ...r, choice } : r))
  outputText.value = buildMergedText(regions.value, outputEol)
}

async function saveOutput(): Promise<void> {
  if (!outputPath.value.trim()) {
    ElMessage.warning(t('diffUi.mergeNoOutputPath'))
    return
  }
  const res = await writeFile({
    path: outputPath.value.trim(),
    content: outputText.value,
    encoding: outputEnc.value
  })
  if (!res.ok) {
    ElMessage.error(t('diffUi.saveFailed', { error: res.error ?? '' }))
    return
  }
  ElMessage.success(t('diffUi.savedToFile'))
}
</script>

<template>
  <div class="bc-merge-root">
    <div class="opts-row bc-toolbar">
      <el-select v-model="enc" size="small" style="width: 150px">
        <el-option v-for="e in ENCODINGS" :key="e.value" :value="e.value" :label="e.label" />
      </el-select>
      <el-button type="primary" size="small" @click="runMerge">{{ t('diffUi.mergeRun') }}</el-button>
      <el-button size="small" text @click="showInputs = !showInputs">
        {{ showInputs ? t('diffUi.collapseEditors') : t('diffUi.editSource') }}
      </el-button>
      <el-checkbox v-model="showCenter" size="small">{{ t('diffUi.mergeShowCenter') }}</el-checkbox>
      <el-checkbox v-model="ignoreSpace" size="small">{{ t('diffUi.ignoreSpace') }}</el-checkbox>
      <el-checkbox v-model="ignoreCase" size="small">{{ t('diffUi.ignoreCase') }}</el-checkbox>
      <template v-if="merged">
        <el-divider direction="vertical" />
        <el-button size="small" text @click="resolveAll('left')">{{ t('diffUi.mergeTakeAllLeft') }}</el-button>
        <el-button size="small" text @click="resolveAll('right')">{{ t('diffUi.mergeTakeAllRight') }}</el-button>
        <el-button size="small" type="success" plain @click="saveOutput">{{ t('diffUi.mergeSaveOutput') }}</el-button>
      </template>
    </div>

    <!-- 一体化三栏路径头（与下方三栏合并区垂直分隔线贯通） -->
    <div class="path-grid" :class="{ two: !showCenter }">
      <div class="pane-hdr">
        <span class="pane-badge">L</span>
        <el-input v-model="leftPath" size="small" class="path-input mono" :placeholder="t('diffUi.mergeLeftPlaceholder')" clearable />
        <button class="hdr-ico-btn" @click="openSide('left')"><el-icon><FolderOpened /></el-icon></button>
      </div>
      <div v-if="showCenter" class="pane-hdr">
        <span class="pane-badge">B</span>
        <el-input v-model="basePath" size="small" class="path-input mono" :placeholder="t('diffUi.mergeBasePlaceholder')" clearable />
        <button class="hdr-ico-btn" @click="openSide('base')"><el-icon><FolderOpened /></el-icon></button>
      </div>
      <div class="pane-hdr">
        <span class="pane-badge">R</span>
        <el-input v-model="rightPath" size="small" class="path-input mono" :placeholder="t('diffUi.mergeRightPlaceholder')" clearable />
        <button class="hdr-ico-btn" @click="openSide('right')"><el-icon><FolderOpened /></el-icon></button>
      </div>
    </div>

    <div v-if="showInputs" class="editors" :class="{ two: !showCenter }">
      <el-input v-model="leftText" type="textarea" :rows="6" class="mono" :placeholder="t('diffUi.mergeLeftPlaceholder')" />
      <el-input v-if="showCenter" v-model="baseText" type="textarea" :rows="6" class="mono" :placeholder="t('diffUi.mergeBasePlaceholder')" />
      <el-input v-model="rightText" type="textarea" :rows="6" class="mono" :placeholder="t('diffUi.mergeRightPlaceholder')" />
    </div>

    <div v-if="merged" class="stats-row">
      <el-tag :type="unresolvedConflicts > 0 ? 'danger' : 'success'" size="small">
        {{ t('diffUi.mergeConflicts', { unresolved: unresolvedConflicts, total: totalConflicts }) }}
      </el-tag>
      <el-tag type="primary" size="small">{{ t('diffUi.mergeAutoCount', { count: autoCount }) }}</el-tag>
      <el-input v-model="outputPath" size="small" class="mono out-path" :placeholder="t('diffUi.mergeOutputPlaceholder')" />
    </div>

    <!-- 合并区块三栏对照 -->
    <div v-if="merged" class="merge-regions mono">
      <div
        v-for="r in regions"
        :key="r.id"
        class="m-region"
        :class="[`mk-${r.kind}`, r.choice !== 'auto' ? 'resolved' : '']"
      >
        <div v-if="r.kind !== 'same'" class="m-bar">
          <span class="m-tag">
            {{
              r.kind === 'conflict'
                ? t('diffUi.mergeKindConflict')
                : r.kind === 'left'
                  ? t('diffUi.mergeKindLeft')
                  : r.kind === 'right'
                    ? t('diffUi.mergeKindRight')
                    : t('diffUi.mergeKindBoth')
            }}
          </span>
          <span class="m-btns">
            <button class="m-btn" :class="{ on: r.choice === 'left' }" @click="setChoice(r.id, 'left')">
              {{ t('diffUi.mergeTakeLeft') }}
            </button>
            <button class="m-btn" :class="{ on: r.choice === 'right' }" @click="setChoice(r.id, 'right')">
              {{ t('diffUi.mergeTakeRight') }}
            </button>
            <button class="m-btn" :class="{ on: r.choice === 'base' }" @click="setChoice(r.id, 'base')">
              {{ t('diffUi.mergeTakeBase') }}
            </button>
            <button class="m-btn" :class="{ on: r.choice === 'both-lr' }" @click="setChoice(r.id, 'both-lr')">
              {{ t('diffUi.mergeTakeBoth') }}
            </button>
          </span>
        </div>
        <div class="m-cols" :class="{ two: !showCenter }">
          <pre class="m-col">{{ r.leftLines.join('\n') }}</pre>
          <pre v-if="showCenter" class="m-col m-base">{{ r.baseLines.join('\n') }}</pre>
          <pre class="m-col">{{ r.rightLines.join('\n') }}</pre>
        </div>
      </div>
    </div>

    <!-- 底部可编辑输出窗格 -->
    <div v-if="merged" class="output-wrap">
      <div class="out-head">{{ t('diffUi.mergeOutputTitle') }}</div>
      <el-input v-model="outputText" type="textarea" :rows="8" class="mono" />
    </div>
  </div>
</template>

<style scoped>
.bc-merge-root {
  display: flex;
  flex-direction: column;
  block-size: 100%;
  min-block-size: 0;
  overflow: clip;
}
.bc-toolbar {
  display: flex;
  align-items: safe center;
  gap: 8px;
  flex-wrap: wrap;
  padding-block: 5px;
  padding-inline: 8px;
  background: var(--el-fill-color-lighter);
  border-block-end: 1px solid var(--el-border-color-lighter);
  flex-shrink: 0;
}
.path-grid {
  display: grid;
  grid-template-columns: repeat(3, minmax(0, 1fr));
  block-size: 30px;
  background: var(--el-fill-color-extra-light);
  border-block-end: 1px solid var(--el-border-color-lighter);
  overflow-y: auto;
  scrollbar-gutter: stable;
  scrollbar-width: thin;
  flex-shrink: 0;
}
.path-grid.two {
  grid-template-columns: repeat(2, minmax(0, 1fr));
}
.pane-hdr {
  display: flex;
  align-items: center;
  gap: 4px;
  min-inline-size: 0;
  padding-inline: 6px 4px;
  border-inline-end: 1px solid var(--el-border-color-lighter);
}
.pane-hdr:last-child {
  border-inline-end: none;
}
.pane-hdr:focus-within {
  background: var(--el-bg-color);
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
.path-input :deep(.el-input__inner) {
  height: 24px;
  line-height: 24px;
  font-size: 12px;
}
.hdr-ico-btn {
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
.hdr-ico-btn:hover {
  background: var(--el-fill-color-dark);
  color: var(--el-text-color-primary);
}
.editors {
  display: grid;
  grid-template-columns: repeat(3, minmax(0, 1fr));
  gap: 6px;
  padding: 6px 8px;
  border-block-end: 1px solid var(--el-border-color-lighter);
  flex-shrink: 0;
}
.editors.two {
  grid-template-columns: repeat(2, minmax(0, 1fr));
}
.mono {
  font-family: var(--font-mono);
}
.stats-row {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 4px 8px;
  background: var(--el-fill-color-darker);
  border-block-end: 1px solid var(--el-border-color-lighter);
  flex-wrap: wrap;
  flex-shrink: 0;
}
.out-path {
  flex: 1 1 200px;
  min-inline-size: 180px;
}
.merge-regions {
  flex: 1 1 0;
  min-block-size: 120px;
  overflow-y: auto;
  scrollbar-gutter: stable;
  overscroll-behavior: contain;
  scrollbar-width: thin;
  scrollbar-color: rgba(144, 147, 153, 0.45) transparent;
  background: var(--el-bg-color-page);
  font-size: 12px;
}
.m-region {
  border-bottom: 1px solid var(--el-border-color-extra-light);
}
.m-bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 2px 8px;
  background: var(--el-fill-color-lighter);
  font-family: var(--el-font-family, sans-serif);
  font-size: 11px;
}
.mk-conflict .m-bar {
  background: rgba(245, 108, 108, 0.18);
  color: var(--el-color-danger);
}
.mk-conflict.resolved .m-bar {
  background: rgba(103, 194, 58, 0.16);
  color: var(--el-color-success);
}
.mk-left .m-bar,
.mk-right .m-bar,
.mk-both-same .m-bar {
  color: var(--el-color-primary);
}
.m-btns {
  display: flex;
  gap: 4px;
}
.m-btn {
  border: 1px solid var(--el-border-color);
  background: none;
  color: var(--el-text-color-regular);
  border-radius: 3px;
  font-size: 11px;
  padding: 1px 6px;
  cursor: pointer;
}
.m-btn.on,
.m-btn:hover {
  border-color: var(--el-color-primary);
  color: var(--el-color-primary);
}
.m-cols {
  display: grid;
  grid-template-columns: repeat(3, minmax(0, 1fr));
}
.m-cols.two {
  grid-template-columns: repeat(2, minmax(0, 1fr));
}
.m-col {
  margin: 0;
  padding: 3px 8px;
  white-space: pre-wrap;
  word-break: break-all;
  border-right: 1px solid var(--el-border-color-extra-light);
}
.m-col:last-child {
  border-right: none;
}
.m-base {
  opacity: 0.85;
}
.mk-conflict .m-cols {
  background: var(--dk-change-row);
}
.output-wrap {
  margin-top: 6px;
}
.out-head {
  font-size: 12px;
  color: var(--el-text-color-secondary);
  margin-bottom: 4px;
}
</style>

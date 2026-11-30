import { useCallback, useEffect, useState } from 'react';
import { Modal } from '../ui/Modal';
import { aiService, type DshVersionInfo } from '../../services/aiService';
import { selectDshUpdateVersion, useDshUpdateStore } from '../../stores/dshUpdateStore';
import { formatDshVersion } from '../../utils/dshUpdate';

/** 弹窗状态机 */
type Phase =
  | { kind: 'checking' }
  | { kind: 'result'; info: DshVersionInfo }
  | { kind: 'error'; message: string };

interface UpdateControlProps {
  /** 弹窗显隐由父级持有：面板内横幅的「查看更新」也要能打开同一个弹窗 */
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** 确认安装/升级 → 交给父级统一执行（进度显示在 AI 面板主体，见 AiPanel.handleInstallDsh） */
  onInstall: () => void;
}

/**
 * 「检查更新」按钮 + 弹窗（dsh 引擎版本）：
 * 有新版时按钮上挂一个红点（静默检查的结果见 stores/dshUpdateStore）；
 * 弹窗只负责「联网查询 + 展示 + 用户确认」——点安装/升级即关弹窗，
 * 实际执行在 AI 面板主体统一显示「正在安装…」（与错误卡「安装 dsh」同入口），
 * 避免两处各播各的进度
 */
export function UpdateControl({ open, onOpenChange, onInstall }: UpdateControlProps) {
  const [phase, setPhase] = useState<Phase>({ kind: 'checking' });
  /** 静默检查发现的新版本（跳过该版本后为空）：只用于按钮红点与 title */
  const updateVersion = useDshUpdateStore(selectDshUpdateVersion);

  const check = useCallback(async () => {
    setPhase({ kind: 'checking' });
    try {
      const info = await aiService.checkUpdate();
      setPhase({ kind: 'result', info });
      // 手动检查永远真查：顺手刷新红点/横幅的全局状态
      useDshUpdateStore.getState().setResult(info, Date.now());
    } catch (e) {
      setPhase({ kind: 'error', message: String(e) });
    }
  }, []);

  // 由头部按钮或面板横幅打开：每次打开都重新联网查（与静默缓存的 TTL 无关）
  useEffect(() => {
    if (open) void check();
  }, [open, check]);

  /** 确认安装/升级：关弹窗，执行交给面板主体（避免弹窗锁进度、面板另走一套） */
  const handleUpgrade = () => {
    if (phase.kind !== 'result') return;
    onOpenChange(false);
    onInstall();
  };

  const installing = phase.kind === 'result' && !phase.info.dsh_found;
  /** 手动指定的运行时：升级只会装进 Nexus 私有目录、被手动那份覆盖，不能给这个按钮 */
  const manual = phase.kind === 'result' && phase.info.source === 'manual';

  return (
    <>
      <button
        className="relative w-6 h-6 flex items-center justify-center rounded text-nexus-muted hover:text-nexus-text hover:bg-nexus-hover/60"
        title={updateVersion
          ? `检查更新（dsh 引擎，有新版本 ${formatDshVersion(updateVersion)}）`
          : '检查更新（dsh 引擎）'}
        onClick={() => onOpenChange(true)}
      >
        <svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor"
          strokeWidth="1.3" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
          <path d="M6 2.5v5" />
          <path d="m3.5 5.5 2.5 2.5 2.5-2.5" />
          <path d="M2 10h8" />
        </svg>
        {updateVersion && (
          <span
            className="absolute top-0.5 right-0.5 w-1.5 h-1.5 rounded-full bg-nexus-warning"
            aria-hidden
          />
        )}
      </button>

      <Modal open={open} title="AI 引擎更新（dsh）" onClose={() => onOpenChange(false)}>
        <div className="space-y-4">
          {phase.kind === 'checking' && (
            <StatusLine spinner text="正在检查版本…" />
          )}

          {phase.kind === 'error' && (
            <div className="space-y-3">
              <StatusLine text="检查失败" error />
              <div className="max-h-[32vh] overflow-auto text-[11.5px] text-nexus-muted leading-relaxed break-all bg-nexus-editor border border-nexus-border rounded-md p-2.5">
                {phase.message}
              </div>
              <div className="flex justify-end">
                <ActionButton onClick={() => void check()}>重试</ActionButton>
              </div>
            </div>
          )}

          {phase.kind === 'result' && (
            <>
              <div className="space-y-2 text-[12px]">
                <VersionRow label="当前版本" value={phase.info.dsh_found ? phase.info.current ?? '未知' : '未安装'} />
                <VersionRow label="最新版本" value={phase.info.latest ?? '—'} highlight={phase.info.outdated} />
              </div>

              {!phase.info.dsh_found ? (
                <p className="text-[11.5px] text-nexus-muted leading-relaxed">
                  未检测到 dsh（DeepSeek Harness CLI）。点下方按钮安装最新版，
                  安装进度将显示在 AI 面板上，装好后自动启动会话。
                </p>
              ) : phase.info.outdated ? (
                <p className="text-[11.5px] text-nexus-muted leading-relaxed">
                  {manual ? (
                    <>
                      当前使用的是<span className="text-nexus-text">你手动指定的 dsh</span>，
                      Nexus 无法代为升级（升级只会装进自带目录，仍被手动那份覆盖）。
                      请在原环境里自行升级。
                    </>
                  ) : (
                    <>
                      有新版本可用。升级会先停止当前 AI 会话，安装进度将显示在 AI 面板上，
                      完成后自动重启会话。
                    </>
                  )}
                </p>
              ) : phase.info.latest ? (
                <p className="text-[11.5px] text-emerald-500/90">已是最新版本 ✓</p>
              ) : null}

              <div className="flex justify-end gap-2">
                {!manual && (phase.info.outdated || !phase.info.dsh_found) && (
                  <ActionButton onClick={handleUpgrade}>
                    {installing ? `安装 ${phase.info.latest ?? '最新版'}` : `升级到 ${phase.info.latest ?? '最新版'}`}
                  </ActionButton>
                )}
                <button
                  className="px-3 py-1 text-[12px] text-nexus-muted hover:text-nexus-text rounded-md hover:bg-nexus-hover/50 transition-colors"
                  onClick={() => onOpenChange(false)}
                >关闭</button>
              </div>
            </>
          )}
        </div>
      </Modal>
    </>
  );
}

/** 版本行（有新版时高亮最新值） */
function VersionRow({ label, value, highlight }: { label: string; value: string; highlight?: boolean }) {
  return (
    <div className="flex items-baseline justify-between">
      <span className="text-nexus-muted">{label}</span>
      <span className={highlight ? 'text-nexus-warning font-medium' : 'text-nexus-text'}>
        {value === '—' || value === '未知' || value.startsWith('v') ? value : `v${value}`}
      </span>
    </div>
  );
}

/** 状态行（spinner / 错误文案共用排版） */
function StatusLine({ text, spinner, error }: { text: string; spinner?: boolean; error?: boolean }) {
  return (
    <div className="flex items-center gap-2.5 text-[12px]">
      {spinner && (
        <span className="w-4 h-4 flex-shrink-0 border-2 border-nexus-accent/30 border-t-nexus-accent rounded-full animate-spin" />
      )}
      {!spinner && !error && <span className="w-4 h-4 flex-shrink-0 text-emerald-500 text-[13px] font-bold">✓</span>}
      {error && <span className="w-4 h-4 flex-shrink-0 text-nexus-error text-[13px] font-bold">✕</span>}
      <span className={error ? 'text-nexus-error' : 'text-nexus-text'}>{text}</span>
    </div>
  );
}

/** 主操作按钮（安装/升级/重试共用样式） */
function ActionButton({ onClick, children }: { onClick: () => void; children: React.ReactNode }) {
  return (
    <button
      className="px-3 py-1 text-[12px] bg-nexus-accent/15 text-nexus-accent rounded-md hover:bg-nexus-accent/25 transition-colors"
      onClick={onClick}
    >{children}</button>
  );
}

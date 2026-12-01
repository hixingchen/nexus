import { useRef, useState } from 'react';

/**
 * 拖拽条：按指针的纵向位移改变高度。
 *
 * `getStartHeight` 在**按下时**取当前实际高度：编辑框用 `offsetHeight`（受控/非受控都准），
 * 预览区用它自己的状态值。拖拽条独立于输入框，滚动条留在框内右侧，互不遮挡。
 */
export function HeightDragHandle({
  getStartHeight,
  minHeight = 40,
  maxHeightRatio = 0.6,
  onChange,
  ariaLabel = '上下拖拽调整高度',
}: {
  getStartHeight: () => number;
  minHeight?: number;
  maxHeightRatio?: number;
  onChange: (height: number) => void;
  ariaLabel?: string;
}) {
  const onPointerDown = (e: React.PointerEvent<HTMLDivElement>) => {
    if (e.button !== 0) return;
    e.preventDefault();
    const startY = e.clientY;
    const startHeight = getStartHeight();
    const maxHeight = Math.max(
      minHeight,
      Math.floor(window.innerHeight * maxHeightRatio),
    );
    const onMove = (ev: PointerEvent) => {
      onChange(Math.min(maxHeight, Math.max(minHeight, startHeight + ev.clientY - startY)));
    };
    const onUp = () => {
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp);
      window.removeEventListener('pointercancel', onUp);
      document.body.style.cursor = '';
      document.body.style.userSelect = '';
    };
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp);
    window.addEventListener('pointercancel', onUp);
    document.body.style.cursor = 'ns-resize';
    document.body.style.userSelect = 'none';
  };

  return (
    <div
      role="separator"
      aria-orientation="horizontal"
      aria-label={ariaLabel}
      title="上下拖拽调整高度"
      onPointerDown={onPointerDown}
      className="group mt-0.5 flex h-2 cursor-ns-resize items-center justify-center"
    >
      <span className="h-0.5 w-9 rounded-full bg-nexus-border group-hover:bg-nexus-muted/60" />
    </div>
  );
}

/**
 * 可纵向拖拽高度的 textarea（启动命令 / 重启前构建命令 / 工具命令 / AI 规则共用）。
 *
 * 为什么不用原生 `resize-y`：Chromium 的拖拽角画在输入框右下角，而内容溢出时
 * 竖向滚动条也在右侧——两个控件叠在同一个角上，看起来像坏了（实测用户反馈）。
 * 这里把拖拽条移到输入框下方。
 *
 * 高度默认只影响本次面板展示，不落库；传入 `height` + `onHeightChange` 后由调用方持有，
 * 可以让编辑与预览共享同一高度（切换模式不跳变）。
 */
export function ResizableTextarea({
  id,
  value,
  onChange,
  placeholder,
  className = '',
  rows = 2,
  minHeight = 40,
  ariaLabel,
  height: heightProp,
  onHeightChange,
}: {
  id?: string;
  value: string;
  onChange: (e: React.ChangeEvent<HTMLTextAreaElement>) => void;
  placeholder?: string;
  className?: string;
  rows?: number;
  minHeight?: number;
  ariaLabel?: string;
  /** 受控高度：传入后拖拽只回调 `onHeightChange`，由调用方保存（切换编辑/预览时共享同一高度） */
  height?: number;
  onHeightChange?: (height: number) => void;
}) {
  const ref = useRef<HTMLTextAreaElement>(null);
  const [innerHeight, setInnerHeight] = useState<number | null>(null);
  const height = heightProp ?? innerHeight;
  const applyHeight = (next: number) => {
    if (onHeightChange) onHeightChange(next);
    else setInnerHeight(next);
  };

  return (
    <>
      <textarea
        ref={ref}
        id={id}
        rows={rows}
        value={value}
        onChange={onChange}
        placeholder={placeholder}
        aria-label={ariaLabel}
        style={height == null ? undefined : { height }}
        className={`${className} resize-none font-mono`}
      />
      <HeightDragHandle
        getStartHeight={() => ref.current?.offsetHeight ?? minHeight}
        minHeight={minHeight}
        onChange={applyHeight}
      />
    </>
  );
}

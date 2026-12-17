/**
 * 尾沿防抖：连续触发时只在最后一次之后 `waitMs` 才执行。
 *
 * 用于 ResizeObserver：拖分隔条 / 缩放窗口时 RO 可能每帧回调一次；PDF 重光栅化、
 * DOCX 整篇 zoom 重排都很贵，逐帧重做会掉帧（甚至上一次渲染还没完成就被取消）。
 * 首帧同步值另由调用方先设一次。
 */
export interface TrailingDebounce {
  run: () => void;
  cancel: () => void;
}

export function createTrailingDebounce(fn: () => void, waitMs = 150): TrailingDebounce {
  let timer: ReturnType<typeof setTimeout> | null = null;
  return {
    run() {
      if (timer !== null) clearTimeout(timer);
      timer = setTimeout(() => {
        timer = null;
        fn();
      }, waitMs);
    },
    cancel() {
      if (timer !== null) {
        clearTimeout(timer);
        timer = null;
      }
    },
  };
}

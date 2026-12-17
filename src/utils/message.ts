/**
 * 错误文案归一化（无任何 import，可被 Node 内置测试器直接跑）。
 *
 * 为什么单独成文件：它是"任何抛出物 → 可读字符串"这条纯规则，也是用户看到的所有错误
 * 文案的来源，值得被断言钉住。原本另一条理由是 `utils/error.ts` 依赖 UI 层
 * （直接 `showNotification`）导致整体进不了 node 测试——该依赖已由 `utils/notify.ts`
 * 的端口反转去掉，`utils/error.ts` 现在同样可测（见 ARCH-17）。
 */

/**
 * 把任意抛出物归一为可读文案。
 *
 * 后端错误有两种形状：
 * - 旧式：字符串（`Result<T, String>`，绝大多数命令）；
 * - 结构化：`{code, message}`（`AppError`，见 src-tauri/src/error.rs；被前端按类型分支的
 *   那几类）。这里读 `message` 展示，不能让结构化错误落到 "[object Object]"。
 */
export function toMessage(e: unknown): string {
  if (typeof e === 'string') return e;
  if (e instanceof Error) return e.message;
  if (e !== null && typeof e === 'object' && typeof (e as { message?: unknown }).message === 'string') {
    return (e as { message: string }).message;
  }
  return String(e);
}

/**
 * 取后端结构化错误的稳定 code（`{code, message}`）；旧式字符串错误 / 普通异常 → undefined。
 *
 * 前端不靠 `.includes('…')` 猜中文文案分支：文案是给用户看的、随时可能改，
 * code 才是协议（如 project_not_found / build_cancelled / file_conflict）。
 */
export function errorCode(e: unknown): string | undefined {
  if (e !== null && typeof e === 'object') {
    const code = (e as { code?: unknown }).code;
    if (typeof code === 'string') return code;
  }
  return undefined;
}

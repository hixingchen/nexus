import { processApi, watchApi, type Service } from '../services/service';
import { notifySystem } from '../services/system';
import { useLogStore } from './logStore';
import { useRunningStore } from './runningStore';
import { notify } from '../utils/notify';
import { reportError, toMessage } from '../utils/error';

/**
 * 服务启停的**共享动作层**（ARCH-7 ①）。
 *
 * 背景：同一套"启动项目"流程此前有两个实现——左侧项目列表（`useProjectList.handleStart`）
 * 与右侧详情页（`useProjectDetail.handleStartAll`）。两处都要：启动/停止全部 → 汇总逐服务
 * 失败清单 → 启动/停止项目级文件监听 → 刷新运行状态 → 清日志（仅停止时）。改一处忘另一处
 * 就成了"左边启动会开监听、右边不会"这类只在特定入口复现的错。
 *
 * 为什么放 store 层而不是抽个 hook：调用方是**事件处理器**（按钮点击），不是渲染期逻辑，
 * 不需要订阅/状态；写成纯函数可以同时被 hook、右键菜单、快捷键复用，也不引入新的订阅点。
 */

/** 启动项目的结果：逐服务失败清单（空 = 全部成功）+ 是否被停止中断 */
export interface StartProjectOutcome {
  errors: string[];
  cancelled: boolean;
}

/** 启动项目：返回逐服务失败清单与取消标记 */
export async function startProjectServices(projectId: string): Promise<StartProjectOutcome> {
  const result = await processApi.startProject(projectId);
  // 启动项目级文件监听（所有 restart_mode 为 1/2 且启用的服务；3=仅 AI 修改后重启不挂监听）；
  // 监听失败不影响"启动成功"结论，
  // 但要留痕——自动重启是这套工具的主要卖点，静默失败会表现为"改了代码没反应"。
  // 被停止取消时必须跳过：停止动作已关掉项目级监听，再开会留下"项目已停止仍在监听"的残留。
  if (!result.cancelled) {
    watchApi.start(projectId).catch((e) => reportError('启动文件监听失败', e, { silent: true }));
  }
  await useRunningStore.getState().refresh();
  return result;
}

/** 停止项目：返回逐服务失败清单；停止后清空本项目所有服务日志（"全部停止"= 主动关闭） */
export async function stopProjectServices(projectId: string, services: Service[]): Promise<string[]> {
  // 后端 stop_project_services 同时停进程与项目级监听（总开关），并回传逐服务失败清单
  const errors = await processApi.stopProject(projectId);
  // 全部停止即"本次运行结束"：日志一并清空（含返回失败的服务——它们下次启动会重新输出，
  // 而旧日志留着只会让下一次排查看到两轮混在一起的输出）
  for (const s of services) {
    useLogStore.getState().clearLogs(s.id);
  }
  await useRunningStore.getState().refresh();
  // 显式停止信号：日志面板据此关闭。只报"确实已不在运行"的那些——停止失败的服务
  // 还在跑，面板不该跟着关（与原先按运行态判定的口径对齐，但只在这个显式动作上判定，
  // 不再对轮询差值做判定，见 runningStore.stopSignal 的说明）
  const stillRunning = new Set(useRunningStore.getState().running.map(r => r.service_id));
  useRunningStore.getState().markStopped(services.map(s => s.id).filter(id => !stillRunning.has(id)));
  return errors;
}

/** 启动项目并把"部分失败"如实告诉用户（调用方只关心是否需要刷新界面） */
export async function startProjectWithFeedback(
  projectId: string,
  projectName: string,
): Promise<void> {
  try {
    const { errors, cancelled } = await startProjectServices(projectId);
    // 用户点「停止」中断了这次启动：停止动作会给出结果，不再报"启动成功/失败"
    if (cancelled) return;
    if (errors.length > 0) {
      const description = errors.join(', ');
      notify({
        variant: 'error',
        title: `「${projectName}」部分服务启动失败`,
        description,
      });
      // 托盘发起的启动时窗口通常是隐藏的：把失败原因送到系统通知
      void notifySystem(`「${projectName}」部分服务启动失败`, description, 'error');
    } else {
      notify({ title: `「${projectName}」已启动`, description: '所有已启用的服务已启动' });
      // 托盘发起的动作窗口通常隐藏：成功也要有反馈，否则用户不知道点没生效
      void notifySystem(`「${projectName}」已启动`, '所有已启用的服务已启动', 'success');
    }
  } catch (e) {
    reportError(`启动「${projectName}」失败`, e);
    void notifySystem(`「${projectName}」启动失败`, toMessage(e), 'error');
  }
}

/** 停止项目并把"部分失败"如实告诉用户 */
export async function stopProjectWithFeedback(
  projectId: string,
  projectName: string,
  services: Service[],
): Promise<void> {
  try {
    const errors = await stopProjectServices(projectId, services);
    if (errors.length > 0) {
      const description = errors.join(', ');
      notify({
        variant: 'error',
        title: `「${projectName}」部分服务停止失败`,
        description,
      });
      void notifySystem(`「${projectName}」部分服务停止失败`, description, 'error');
    } else {
      notify({ variant: 'info', title: `「${projectName}」已停止`, description: '所有服务已停止' });
      void notifySystem(`「${projectName}」已停止`, '所有服务已停止', 'success');
    }
  } catch (e) {
    reportError(`停止「${projectName}」失败`, e);
    void notifySystem(`「${projectName}」停止失败`, toMessage(e), 'error');
  }
}

/**
 * 启动单个服务（服务卡片按钮/右键菜单）。
 *
 * 单服务启动时同步启动该服务的文件监听（与"项目级监听"是两条路：单服务启动不会启动
 * 项目级监听，否则会顺带监听该项目下其他服务）。
 */
export async function startSingleService(projectId: string, serviceId: string): Promise<void> {
  await processApi.start(serviceId);
  watchApi.start(projectId, serviceId).catch((e) => reportError('启动文件监听失败', e, { silent: true }));
  // 立即刷新运行状态（与项目级启动同口径）：否则卡片要等 3 秒轮询才从"未运行"
  // 跳到"运行中"，动作按钮在这段时间里会闪一下（日志按钮出现 → 消失 → 再出现）
  await useRunningStore.getState().refresh();
}

/**
 * 构建并启动单个服务（先构建，成功才启动）。
 *
 * 与 `startSingleService` 同口径追加文件监听：构建成功启动后，模式 1/2 的服务仍需监听
 * 后续改动；少了这一步会表现为"构建并启动后改代码不再自动重启"。
 */
export async function buildStartSingleService(projectId: string, serviceId: string): Promise<void> {
  await processApi.buildAndStart(serviceId);
  watchApi.start(projectId, serviceId).catch((e) => reportError('启动文件监听失败', e, { silent: true }));
  // 构建成功后服务已启动：立即刷新，别等 3 秒轮询才切换运行态
  await useRunningStore.getState().refresh();
}

/**
 * 构建并重启单个服务（手动「构建并重启」；运行中/未运行都可用）。
 *
 * 与 buildStartSingleService 同口径：构建成功启动后补挂文件监听、立即刷新运行状态。
 * 纯重启（不构建）走 `processApi.restart`，两者不要混用。
 */
export async function buildRestartSingleService(projectId: string, serviceId: string): Promise<void> {
  await processApi.buildAndRestart(serviceId);
  watchApi.start(projectId, serviceId).catch((e) => reportError('启动文件监听失败', e, { silent: true }));
  await useRunningStore.getState().refresh();
}

/** 停止单个服务：连同它的文件监听一起停（否则改了代码还会触发重启已停的服务） */
export async function stopSingleService(projectId: string, serviceId: string): Promise<void> {
  await processApi.stop(serviceId);
  watchApi.stop(projectId, serviceId).catch((e) => reportError('停止文件监听失败', e, { silent: true }));
  useLogStore.getState().clearLogs(serviceId);
  // 显式停止信号：日志面板据此关闭（只认用户动作，不认重启中间的空窗）
  useRunningStore.getState().markStopped([serviceId]);
  // 停止完成立即刷新（构建中停止也走这里：取消后服务保持停止，状态当场落地）
  await useRunningStore.getState().refresh();
}

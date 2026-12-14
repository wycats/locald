import { startService, stopService, restartService, resetService } from '$lib/api';
import { pendingActions } from '$lib/stores/actions';
import { toasts } from '$lib/stores/toasts';

export async function startServiceWithFeedback(
	name: string,
	instanceId: string | null | undefined
): Promise<boolean> {
	const id = instanceId ?? null;
	pendingActions.start(name, id, 'start');
	try {
		await startService(name, id);
		toasts.success(`Started ${name}`);
		return true;
	} catch (e) {
		toasts.error(`Failed to start ${name}: ${e instanceof Error ? e.message : String(e)}`);
		return false;
	} finally {
		pendingActions.finish(name, id, 'start');
	}
}

export async function stopServiceWithFeedback(
	name: string,
	instanceId: string | null | undefined
): Promise<boolean> {
	const id = instanceId ?? null;
	pendingActions.start(name, id, 'stop');
	try {
		await stopService(name, id);
		toasts.success(`Stopped ${name}`);
		return true;
	} catch (e) {
		toasts.error(`Failed to stop ${name}: ${e instanceof Error ? e.message : String(e)}`);
		return false;
	} finally {
		pendingActions.finish(name, id, 'stop');
	}
}

export async function restartServiceWithFeedback(
	name: string,
	instanceId: string | null | undefined
): Promise<boolean> {
	const id = instanceId ?? null;
	pendingActions.start(name, id, 'restart');
	try {
		await restartService(name, id);
		toasts.success(`Restarted ${name}`);
		return true;
	} catch (e) {
		toasts.error(`Failed to restart ${name}: ${e instanceof Error ? e.message : String(e)}`);
		return false;
	} finally {
		pendingActions.finish(name, id, 'restart');
	}
}

export async function resetServiceWithFeedback(
	name: string,
	instanceId: string | null | undefined
): Promise<boolean> {
	if (
		!confirm(
			`Reset "${name}"? This will restart the service and delete any database data managed by locald.`
		)
	) {
		return false;
	}

	const id = instanceId ?? null;
	pendingActions.start(name, id, 'reset');
	try {
		await resetService(name, id);
		toasts.success(`Reset ${name}`);
		return true;
	} catch (e) {
		toasts.error(`Failed to reset ${name}: ${e instanceof Error ? e.message : String(e)}`);
		return false;
	} finally {
		pendingActions.finish(name, id, 'reset');
	}
}

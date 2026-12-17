/** Thin wrapper over the control endpoints. */

import type {
  ApiError,
  ChannelId,
  ChannelPreset,
  DeviceProfile,
  LogFile,
  LogSettings,
  Protection,
  Setpoint,
} from './types';
import type { History } from './history';

export class ApiFailure extends Error {
  constructor(readonly detail: ApiError) {
    super(detail.message);
    this.name = 'ApiFailure';
  }
}

async function request<T>(url: string, method: string, body?: unknown): Promise<T> {
  const response = await fetch(url, {
    method,
    headers: body === undefined ? {} : { 'content-type': 'application/json' },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  if (response.ok) {
    if (response.status === 204) return undefined as T;
    return (await response.json()) as T;
  }

  // The server always sends a typed error body; fall back only if something
  // else answered.
  let detail: ApiError;
  try {
    detail = (await response.json()) as ApiError;
  } catch {
    detail = { code: 'UNEXPECTED', message: `Request failed (${response.status})` };
  }
  throw new ApiFailure(detail);
}

const send = (url: string, method: string, body: unknown) =>
  request<void>(url, method, body);

export const setSetpoint = (slot: string, channel: ChannelId, sp: Setpoint) =>
  send(`/api/devices/${slot}/channels/${channel}/setpoint`, 'PUT', sp);

export const setProtection = (slot: string, channel: ChannelId, p: Protection) =>
  send(`/api/devices/${slot}/channels/${channel}/protection`, 'PUT', p);

export const setOutput = (slot: string, channel: ChannelId, on: boolean) =>
  send(`/api/devices/${slot}/channels/${channel}/output`, 'POST', { on });

export const setLogging = (slot: string, channel: ChannelId, enabled: boolean) =>
  send(`/api/devices/${slot}/channels/${channel}/log`, 'PUT', { enabled });

export const getLogSettings = () => request<LogSettings>('/api/log', 'GET');

/** Log the channel to a file of its own from now on; switches logging on. */
export const newLogFile = (slot: string, channel: ChannelId, label: string | null) =>
  request<{ file: string }>(`/api/devices/${slot}/channels/${channel}/log/new-file`, 'POST', {
    label,
  });

export const listLogFiles = () => request<LogFile[]>('/api/log/files', 'GET');

/** A plain link target, the browser does the download. */
export const logFileUrl = (name: string) => `/api/log/files/${encodeURIComponent(name)}`;

export const setLogInterval = (interval_secs: number) =>
  request<LogSettings>('/api/log', 'PUT', { interval_secs });

export const getHistory = (slot: string, channel: ChannelId, since: number, points: number) =>
  request<History>(
    `/api/devices/${slot}/channels/${channel}/history?since=${since}&points=${points}`,
    'GET',
  );

// -- presets and profiles ---------------------------------------------------

export const listPresets = () => request<ChannelPreset[]>('/api/presets', 'GET');

export const createPreset = (preset: Omit<ChannelPreset, 'id'>) =>
  request<ChannelPreset>('/api/presets', 'POST', preset);

export const updatePreset = (id: number, preset: Omit<ChannelPreset, 'id'>) =>
  request<ChannelPreset>(`/api/presets/${id}`, 'PUT', preset);

export const deletePreset = (id: number) =>
  request<void>(`/api/presets/${id}`, 'DELETE');

/** A binding as the API accepts it — preset by id, channel as a string. */
export interface NewBinding {
  slot: string;
  channel: string;
  preset_id: number;
  sequence_order: number;
  delay_ms: number;
  output_on: boolean;
}

export interface NewProfile {
  name: string;
  description: string;
  bindings: NewBinding[];
}

export const createProfile = (profile: NewProfile) =>
  request<DeviceProfile>('/api/profiles', 'POST', profile);

/** Replaces the profile wholesale, bindings included. */
export const updateProfile = (id: number, profile: NewProfile) =>
  request<DeviceProfile>(`/api/profiles/${id}`, 'PUT', profile);

export const listProfiles = () => request<DeviceProfile[]>('/api/profiles', 'GET');

export const deleteProfile = (id: number) =>
  request<void>(`/api/profiles/${id}`, 'DELETE');

/** Stages setpoints. Never energises — see `powerOnProfile`. */
export const applyProfile = (id: number, force = false) =>
  request<DeviceProfile>(
    `/api/profiles/${id}/apply${force ? '?force=true' : ''}`,
    'POST',
  );

/** The only call that puts energy into a device. */
export const powerOnProfile = (id: number) =>
  request<DeviceProfile>(`/api/profiles/${id}/power-on`, 'POST');

export const powerOffProfile = (id: number) =>
  request<DeviceProfile>(`/api/profiles/${id}/power-off`, 'POST');

/** Off, settle, then back up in sequence — for a device under test that wedged. */
export const powerCycleProfile = (id: number) =>
  request<DeviceProfile>(`/api/profiles/${id}/power-cycle`, 'POST');

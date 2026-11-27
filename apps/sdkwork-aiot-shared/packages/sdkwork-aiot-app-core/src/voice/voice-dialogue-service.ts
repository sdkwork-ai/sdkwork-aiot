import type { AiotAgentService } from '../agent/agent-service';
import type { AiotAgentsDialoguePort, AiotVoiceDialoguePort } from '../ports/dialogue-ports';
import type { AiotVoiceDevice } from '../types/conversation';
import type { AiotVoiceService } from './voice-service';

export interface AiotVoiceDialogueCatalog {
  agentsConfigured: boolean;
  devices: AiotVoiceDevice[];
  isListening: boolean;
  isSpeaking: boolean;
  lastAssistantReply: string;
  selectedDeviceId: string | null;
  transcript: string;
  voiceConfigured: boolean;
}

export interface CreateAiotVoiceDialogueServiceOptions {
  agentService: AiotAgentService;
  agentsDialoguePort?: AiotAgentsDialoguePort;
  voiceDialoguePort?: AiotVoiceDialoguePort;
  voiceService: AiotVoiceService;
}

export interface RunDialogueTurnOptions {
  /** When true (default), synthesize or speak the assistant reply after chat completes. */
  speakReply?: boolean;
}

export interface VoiceDialogueListenOptions {
  autoRunDialogue?: boolean;
  maxRecordingMs?: number;
  onDialogueComplete?: (reply: string) => void;
  onDialogueError?: (error: Error) => void;
}

export interface AiotVoiceDialogueService {
  getCatalog(): Promise<AiotVoiceDialogueCatalog>;
  runDialogueTurn(text: string, options?: RunDialogueTurnOptions): Promise<string>;
  selectDevice(deviceId: string | null): void;
  speakSelected(text: string): Promise<void>;
  startListening(
    onTranscript: (text: string, isFinal: boolean) => void,
    options?: VoiceDialogueListenOptions,
  ): Promise<void>;
  stopListening(): void;
}

export function createAiotVoiceDialogueService(
  options: CreateAiotVoiceDialogueServiceOptions,
): AiotVoiceDialogueService {
  const { agentService, voiceService } = options;
  const agentsDialoguePort = options.agentsDialoguePort;
  const voiceDialoguePort = options.voiceDialoguePort;

  let selectedDeviceId: string | null = null;
  let cachedDevices: AiotVoiceDevice[] = [];
  let transcript = '';
  let lastAssistantReply = '';
  let dialogueSessionId: string | null = null;
  let isSpeaking = false;
  let dialogueInFlight = false;
  let dialogueGeneration = 0;
  let deviceListGeneration = 0;

  function dialogueAborted(): Error {
    const error = new Error('Voice dialogue was cancelled because the device changed.');
    error.name = 'AbortError';
    return error;
  }

  function resolveDialogueDeviceId(): string {
    if (selectedDeviceId) {
      return selectedDeviceId;
    }
    return 'voice-dialogue';
  }

  function resolveSelectedDevice(): AiotVoiceDevice | undefined {
    if (!selectedDeviceId) {
      return undefined;
    }
    return cachedDevices.find((device) => device.deviceId === selectedDeviceId);
  }

  async function refreshVoiceDevices(): Promise<boolean> {
    const generation = ++deviceListGeneration;
    const devices = await voiceService.listVoiceDevices();
    if (generation !== deviceListGeneration) {
      return false;
    }
    cachedDevices = devices;
    if (!selectedDeviceId && cachedDevices[0]) {
      selectedDeviceId = cachedDevices[0].deviceId;
    }
    return true;
  }

  async function speakReply(text: string): Promise<void> {
    const normalized = text.trim();
    if (!normalized) {
      return;
    }

    if (cachedDevices.length === 0) {
      await refreshVoiceDevices();
    }

    isSpeaking = true;
    try {
      const selectedDevice = resolveSelectedDevice();

      // Prefer on-device playback when the selected hardware is online.
      if (selectedDevice?.online) {
        await voiceService.speakOnDevice(
          selectedDevice.deviceId,
          normalized,
          dialogueSessionId ?? undefined,
        );
        return;
      }

      if (voiceDialoguePort?.configured) {
        await voiceService.speakViaCloud(normalized);
        return;
      }

      if (selectedDeviceId) {
        await voiceService.speakOnDevice(
          selectedDeviceId,
          normalized,
          dialogueSessionId ?? undefined,
        );
        return;
      }

      await voiceService.speakLocally(normalized);
    } finally {
      isSpeaking = false;
    }
  }

  async function runDialogueTurnInternal(
    text: string,
    runOptions: RunDialogueTurnOptions = {},
  ): Promise<string> {
    if (dialogueInFlight) {
      throw new Error('上一轮对话尚未结束，请稍候。');
    }
    dialogueInFlight = true;
    const generation = dialogueGeneration;
    try {
      const normalized = text.trim();
      if (!normalized) {
        throw new Error('请输入或说出有效内容后再发起对话。');
      }

      if (!selectedDeviceId && cachedDevices.length === 0) {
        await refreshVoiceDevices();
        if (generation !== dialogueGeneration) {
          throw dialogueAborted();
        }
      }
      const deviceId = resolveDialogueDeviceId();

      if (!dialogueSessionId) {
        const session = agentService.createSession(deviceId, 'AIoT 语音对话');
        dialogueSessionId = session.id;
      }

      const reply = await agentService.sendMessage({
        deviceId,
        sessionId: dialogueSessionId,
        text: normalized,
      });
      if (generation !== dialogueGeneration) {
        throw dialogueAborted();
      }

      lastAssistantReply = reply.content;
      if (runOptions.speakReply !== false) {
        await speakReply(reply.content);
      }
      if (generation !== dialogueGeneration) {
        throw dialogueAborted();
      }
      return reply.content;
    } catch (error) {
      if (generation !== dialogueGeneration) {
        throw dialogueAborted();
      }
      throw error;
    } finally {
      dialogueInFlight = false;
    }
  }

  async function getCatalogInternal(): Promise<AiotVoiceDialogueCatalog> {
    await refreshVoiceDevices();

    return {
      agentsConfigured: Boolean(agentsDialoguePort?.configured),
      devices: cachedDevices,
      isListening: voiceService.isListening(),
      isSpeaking,
      lastAssistantReply,
      selectedDeviceId,
      transcript,
      voiceConfigured: Boolean(voiceDialoguePort?.configured),
    };
  }

  return {
    getCatalog() {
      return getCatalogInternal();
    },

    runDialogueTurn(text, runOptions = {}) {
      return runDialogueTurnInternal(text, runOptions);
    },

    selectDevice(deviceId) {
      if (selectedDeviceId === deviceId) {
        return;
      }
      selectedDeviceId = deviceId;
      dialogueSessionId = null;
      dialogueGeneration += 1;
      deviceListGeneration += 1;
      voiceService.stopListening();
    },

    speakSelected(text) {
      return speakReply(text);
    },

    async startListening(onTranscript, listenOptions = {}) {
      transcript = '';
      await voiceService.startListening(async (value, isFinal) => {
        transcript = value;
        onTranscript(value, isFinal);

        if (!isFinal || !listenOptions.autoRunDialogue || !value.trim()) {
          return;
        }

        const generation = dialogueGeneration;
        try {
          const reply = await runDialogueTurnInternal(value.trim());
          if (generation !== dialogueGeneration) {
            return;
          }
          listenOptions.onDialogueComplete?.(reply);
        } catch (error) {
          if (generation !== dialogueGeneration) {
            return;
          }
          const normalizedError = error instanceof Error ? error : new Error('语音对话失败');
          listenOptions.onDialogueError?.(normalizedError);
          onTranscript(normalizedError.message, true);
        }
      }, {
        maxRecordingMs: listenOptions.maxRecordingMs,
      });
    },

    stopListening() {
      voiceService.stopListening();
    },
  };
}

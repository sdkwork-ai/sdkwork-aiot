import type { SdkworkAiotAppClient } from '@sdkwork/aiot-app-sdk';

import {
  createAiotCommandService,
  pollCommandResult,
  type AiotCommandService,
} from '../command/command-service';
import type { AiotVoiceDialoguePort } from '../ports/dialogue-ports';
import { listDevicePagesForPicker } from '../device/device-pagination';
import type { AiotVoiceDevice } from '../types/conversation';
import { readRecord, readString } from '../utils/session';

export interface CreateAiotVoiceServiceOptions {
  aiotClient: SdkworkAiotAppClient;
  commandService?: AiotCommandService;
  speechRecognition?: SpeechRecognitionLike | null;
  speechSynthesis?: SpeechSynthesis | null;
  voiceDialoguePort?: AiotVoiceDialoguePort;
}

export interface SpeechRecognitionLike {
  abort(): void;
  addEventListener(type: 'end' | 'error' | 'result', listener: EventListener): void;
  continuous: boolean;
  interimResults: boolean;
  lang: string;
  removeEventListener(type: 'end' | 'error' | 'result', listener: EventListener): void;
  start(): void;
  stop(): void;
}

async function invokeListenResult(
  onResult: (text: string, isFinal: boolean) => void | Promise<void>,
  text: string,
  isFinal: boolean,
): Promise<void> {
  await onResult(text, isFinal);
}
const MAX_MEDIA_RECORDING_MS = 30_000;
const DEVICE_SPEAK_POLL_INTERVAL_MS = 300;
const DEFAULT_SPEECH_RECOGNITION_LANG = 'zh-CN';
const DEVICE_SPEAK_POLL_MAX_ATTEMPTS = 24;
const AUDIO_PLAYBACK_TIMEOUT_MS = 60_000;

export interface StartListeningOptions {
  /** Maximum MediaRecorder capture duration before auto-stop (sdkwork-voice STT path). */
  maxRecordingMs?: number;
}

export interface AiotVoiceService {
  isCloudVoiceConfigured(): boolean;
  isListening(): boolean;
  listVoiceDevices(): Promise<AiotVoiceDevice[]>;
  speakOnDevice(deviceId: string, text: string, sessionId?: string): Promise<void>;
  speakLocally(text: string, lang?: string): Promise<void>;
  speakViaCloud(text: string, options?: { model?: string; voice?: string }): Promise<void>;
  startListening(
    onResult: (text: string, isFinal: boolean) => void,
    options?: StartListeningOptions,
  ): Promise<void>;
  stopListening(): void;
}

function mapVoiceDevice(device: Record<string, unknown>): AiotVoiceDevice {
  const metadata = readRecord(device.metadata);
  const deviceId = readString(device.deviceId) || readString(device.id);
  const chipFamily = readString(device.chipFamily) || readString(metadata.chipFamily) || undefined;
  const productId = readString(device.productId) || undefined;
  const status = readString(device.status, 'offline');

  return {
    chipFamily,
    deviceId,
    displayName: readString(device.displayName, deviceId),
    online: status.toLowerCase() === 'online',
    productId,
    status,
  };
}

function resolveBrowserSpeechRecognition(): SpeechRecognitionLike | null {
  if (typeof window === 'undefined') {
    return null;
  }

  const candidate = (window as Window & {
    SpeechRecognition?: new () => SpeechRecognitionLike;
    webkitSpeechRecognition?: new () => SpeechRecognitionLike;
  }).SpeechRecognition
    ?? (window as Window & { webkitSpeechRecognition?: new () => SpeechRecognitionLike }).webkitSpeechRecognition;

  return candidate ? new candidate() : null;
}

async function playAudioUrl(url: string, signal: AbortSignal): Promise<void> {
  if (typeof window === 'undefined') {
    return;
  }

  await new Promise<void>((resolve, reject) => {
    const audio = new Audio(url);
    let settled = false;
    const cleanup = () => {
      clearTimeout(timer);
      signal.removeEventListener('abort', onAbort);
      audio.onended = null;
      audio.onerror = null;
      audio.pause();
      audio.removeAttribute('src');
      audio.load();
    };
    const finish = (error?: Error) => {
      if (settled) {
        return;
      }
      settled = true;
      cleanup();
      if (error) {
        reject(error);
      } else {
        resolve();
      }
    };
    const onAbort = () => {
      const error = new Error('Audio playback aborted.');
      error.name = 'AbortError';
      finish(error);
    };
    const timer = setTimeout(() => finish(new Error('Synthesized audio playback timed out.')), AUDIO_PLAYBACK_TIMEOUT_MS);
    signal.addEventListener('abort', onAbort, { once: true });
    if (signal.aborted) {
      onAbort();
      return;
    }
    audio.onended = () => finish();
    audio.onerror = () => finish(new Error('Failed to play synthesized audio.'));
    void audio.play().catch((error: unknown) => {
      finish(error instanceof Error ? error : new Error('Failed to play synthesized audio.'));
    });
  });
}

export function createAiotVoiceService(
  options: CreateAiotVoiceServiceOptions,
): AiotVoiceService {
  const commandService = options.commandService ?? createAiotCommandService(options);
  const voiceDialoguePort = options.voiceDialoguePort;
  const speechRecognition = options.speechRecognition ?? resolveBrowserSpeechRecognition();
  const speechSynthesis = options.speechSynthesis
    ?? (typeof window !== 'undefined' ? window.speechSynthesis : null);

  let listening = false;
  let activeRecognition: SpeechRecognitionLike | null = null;
  let activeResultHandler: EventListener | null = null;
  let activeErrorHandler: EventListener | null = null;
  let activeEndHandler: EventListener | null = null;
  let listenGeneration = 0;
  let activeMediaCapture: {
    recorder: MediaRecorder;
    stream: MediaStream;
    timer?: ReturnType<typeof setTimeout>;
  } | null = null;
  let activePlaybackController: AbortController | null = null;
  let activeLocalPlaybackCleanup: (() => void) | null = null;

  const releaseMediaCapture = () => {
    const capture = activeMediaCapture;
    activeMediaCapture = null;
    if (!capture) {
      return;
    }
    if (capture.timer) {
      clearTimeout(capture.timer);
    }
    capture.stream.getTracks().forEach((track) => track.stop());
  };

  const detachSpeechRecognitionListeners = () => {
    if (!speechRecognition) {
      return;
    }
    if (activeResultHandler) {
      speechRecognition.removeEventListener('result', activeResultHandler);
      activeResultHandler = null;
    }
    if (activeErrorHandler) {
      speechRecognition.removeEventListener('error', activeErrorHandler);
      activeErrorHandler = null;
    }
    if (activeEndHandler) {
      speechRecognition.removeEventListener('end', activeEndHandler);
      activeEndHandler = null;
    }
  };

  return {
    isCloudVoiceConfigured() {
      return Boolean(voiceDialoguePort?.configured);
    },

    isListening() {
      return listening;
    },

    async listVoiceDevices() {
      const devices = await listDevicePagesForPicker(options.aiotClient);
      return devices
        .map((device) => mapVoiceDevice(readRecord(device)))
        .filter((device) => device.deviceId.length > 0);
    },

    async speakOnDevice(deviceId, text, sessionId) {
      const command = await commandService.speak(deviceId, text, sessionId);
      if (!command.commandId) {
        return;
      }

      try {
        await pollCommandResult(options.aiotClient, deviceId, command.commandId, {
          intervalMs: DEVICE_SPEAK_POLL_INTERVAL_MS,
          maxAttempts: DEVICE_SPEAK_POLL_MAX_ATTEMPTS,
        });
      } catch {
        // Some devices accept speak asynchronously without a completion event.
      }
    },

    async speakLocally(text, lang = 'zh-CN') {
      if (!speechSynthesis || typeof SpeechSynthesisUtterance === 'undefined') {
        return;
      }

      activePlaybackController?.abort();
      activePlaybackController = null;
      activeLocalPlaybackCleanup?.();
      activeLocalPlaybackCleanup = null;
      speechSynthesis.cancel();
      await new Promise<void>((resolve) => {
        const utterance = new SpeechSynthesisUtterance(text);
        const finish = () => {
          clearTimeout(timer);
          utterance.onend = null;
          utterance.onerror = null;
          if (activeLocalPlaybackCleanup === finish) {
            activeLocalPlaybackCleanup = null;
          }
          resolve();
        };
        const timer = setTimeout(finish, AUDIO_PLAYBACK_TIMEOUT_MS);
        utterance.lang = lang;
        utterance.onend = finish;
        utterance.onerror = finish;
        activeLocalPlaybackCleanup = finish;
        speechSynthesis.speak(utterance);
      });
    },

    async speakViaCloud(text, synthesisOptions) {
      if (!voiceDialoguePort?.configured) {
        throw new Error('sdkwork-voice dialogue port is not configured.');
      }

      const result = await voiceDialoguePort.synthesize(text, synthesisOptions);
      if (result.audioUrl) {
        activePlaybackController?.abort();
        const controller = new AbortController();
        activePlaybackController = controller;
        try {
          await playAudioUrl(result.audioUrl, controller.signal);
        } finally {
          if (activePlaybackController === controller) {
            activePlaybackController = null;
          }
        }
        return;
      }

      await this.speakLocally(text);
    },

    async startListening(onResult, listenOptions = {}) {
      if (listening) {
        return;
      }
      const generation = ++listenGeneration;
      if (voiceDialoguePort?.transcribe && typeof MediaRecorder !== 'undefined' && navigator.mediaDevices) {
        try {
          const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
          if (generation !== listenGeneration) {
            stream.getTracks().forEach((track) => track.stop());
            return;
          }
          let recorder: MediaRecorder;
          try {
            recorder = new MediaRecorder(stream);
          } catch (error) {
            stream.getTracks().forEach((track) => track.stop());
            throw error;
          }
          const chunks: Blob[] = [];
          const maxRecordingMs = listenOptions.maxRecordingMs ?? MAX_MEDIA_RECORDING_MS;
          const capture = { recorder, stream } as NonNullable<typeof activeMediaCapture>;
          activeMediaCapture = capture;
          listening = true;
          activeRecognition = null;

          recorder.ondataavailable = (event) => {
            if (event.data.size > 0) {
              chunks.push(event.data);
            }
          };

          recorder.onstop = async () => {
            if (activeMediaCapture !== capture) {
              return;
            }
            releaseMediaCapture();
            listening = false;
            activeRecognition = null;
            if (chunks.length === 0) {
              await invokeListenResult(onResult, '', true);
              return;
            }

            try {
              const blob = new Blob(chunks, { type: recorder.mimeType || 'audio/webm' });
              const result = await voiceDialoguePort.transcribe!({
                audioBlob: blob,
                fileName: 'aiot-input.webm',
                language: 'zh',
              });
              if (generation === listenGeneration) {
                await invokeListenResult(onResult, result.text, true);
              }
            } catch (error) {
              if (generation === listenGeneration) {
                const message = error instanceof Error ? error.message : '语音识别失败';
                await invokeListenResult(onResult, message, true);
              }
            }
          };

          recorder.start();
          capture.timer = setTimeout(() => {
            if (recorder.state === 'recording') {
              recorder.stop();
            }
          }, maxRecordingMs);

          const stopRecorder = () => {
            if (recorder.state !== 'inactive') {
              recorder.stop();
            }
          };
          activeRecognition = {
            abort: stopRecorder,
            addEventListener: () => undefined,
            continuous: false,
            interimResults: false,
            lang: DEFAULT_SPEECH_RECOGNITION_LANG,
            removeEventListener: () => undefined,
            start: () => undefined,
            stop: stopRecorder,
          };
          return;
        } catch (error) {
          if (generation !== listenGeneration) {
            return;
          }
          releaseMediaCapture();
          listening = false;
          const message = error instanceof Error ? error.message : '麦克风不可用';
          onResult(message, true);
          return;
        }
      }

      if (!speechRecognition || listening) {
        return;
      }

      detachSpeechRecognitionListeners();

      listening = true;
      activeRecognition = speechRecognition;
      speechRecognition.continuous = false;
      speechRecognition.interimResults = true;
      speechRecognition.lang = DEFAULT_SPEECH_RECOGNITION_LANG;

      const handleResult = async (event: Event) => {
        if (generation !== listenGeneration || activeRecognition !== speechRecognition) {
          return;
        }
        const resultEvent = event as Event & {
          results: ArrayLike<{ 0: { transcript: string }; isFinal: boolean }>;
        };

        const latest = resultEvent.results[resultEvent.results.length - 1];
        if (!latest) {
          return;
        }

        await invokeListenResult(onResult, latest[0].transcript, latest.isFinal);
      };

      const handleError = async () => {
        if (generation !== listenGeneration || activeRecognition !== speechRecognition) {
          return;
        }
        listening = false;
        activeRecognition = null;
        detachSpeechRecognitionListeners();
        await invokeListenResult(onResult, '浏览器语音识别失败', true);
      };

      const handleEnd = () => {
        if (generation !== listenGeneration || activeRecognition !== speechRecognition) {
          return;
        }
        listening = false;
        activeRecognition = null;
        detachSpeechRecognitionListeners();
      };

      activeResultHandler = handleResult as EventListener;
      activeErrorHandler = handleError as EventListener;
      activeEndHandler = handleEnd as EventListener;
      speechRecognition.addEventListener('result', activeResultHandler);
      speechRecognition.addEventListener('error', activeErrorHandler);
      speechRecognition.addEventListener('end', activeEndHandler);
      try {
        speechRecognition.start();
      } catch (error) {
        activeRecognition = null;
        listening = false;
        detachSpeechRecognitionListeners();
        throw error;
      }
    },

    stopListening() {
      listenGeneration += 1;
      activePlaybackController?.abort();
      activePlaybackController = null;
      activeLocalPlaybackCleanup?.();
      activeLocalPlaybackCleanup = null;
      speechSynthesis?.cancel();
      const recognition = activeRecognition;
      detachSpeechRecognitionListeners();
      activeRecognition = null;
      listening = false;
      releaseMediaCapture();
      try {
        recognition?.stop();
      } catch {
        // Browser teardown can invalidate recognition; owned media is already released.
      }
    },
  };
}

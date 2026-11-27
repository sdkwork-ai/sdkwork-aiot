import { afterEach, describe, expect, it, vi } from 'vitest';
import { sha256Hash } from '@sdkwork/utils';

import {
  createAiotAgentService,
  createAiotAgentsDialoguePortFromSdk,
  createAiotCommandService,
  createAiotVoiceDialogueService,
  createAiotVoiceService,
  pollCommandResult,
} from '../src';

describe('aiot-app-core command service', () => {
  it('sends speak commands through sdkwork-aiot-app-sdk', async () => {
    const create = vi.fn().mockResolvedValue({
      accepted: true,
      resourceId: 'cmd-1',
      status: 'accepted',
    });

    const service = createAiotCommandService({
      aiotClient: {
        iot: {
          devices: {
            commands: {
              create,
            },
          },
        },
      } as never,
    });

    const command = await service.speak('dev-1', 'hello');

    expect(create).toHaveBeenCalledWith(
      'dev-1',
      {
        capabilityName: 'audio.playback',
        commandName: 'speak',
        payload: { lang: 'zh-CN', text: 'hello' },
      },
      expect.objectContaining({ idempotencyKey: expect.any(String) }),
    );
    expect(command.commandId).toBe('cmd-1');
  });

  it('polls command completion through devices.commands.retrieve', async () => {
    const retrieve = vi
      .fn()
      .mockResolvedValueOnce({ status: 'accepted' })
      .mockResolvedValueOnce({
        commandId: 'cmd-1',
        deviceId: 'dev-1',
        status: 'completed',
        capabilityName: 'audio.playback',
        commandName: 'speak',
        createdAt: '2026-07-06T00:00:00.000Z',
        requestPayload: {},
        result: { resultPayload: { text: 'done' } },
      });

    const result = await pollCommandResult(
      {
        iot: {
          devices: {
            commands: {
              retrieve,
            },
          },
        },
      } as never,
      'dev-1',
      'cmd-1',
      { intervalMs: 0, maxAttempts: 3 },
    );

    expect(retrieve).toHaveBeenCalledWith('dev-1', 'cmd-1');
    expect(result?.status).toBe('completed');
  });
});

describe('aiot-app-core agent service', () => {
  it('uses canonical sdkwork-agents session and turn contracts', async () => {
    const createSession = vi.fn().mockResolvedValue({ sessionId: 'session.aiot.voice' });
    const sendChatSync = vi.fn().mockResolvedValue({
      items: [
        { content: 'user request', kind: 'user_input' },
        { content: 'agents reply', kind: 'assistant_output' },
      ],
    });
    const port = createAiotAgentsDialoguePortFromSdk({
      configured: true,
      createSession,
      entrySurface: 'pc',
      resolveAgentId: () => 'agent.aiot.assistant',
      sendChatSync,
    });

    await expect(
      port.createRemoteSession('agent.aiot.assistant', 'Living room assistant'),
    ).resolves.toBe('session.aiot.voice');
    await expect(port.sendChat({
      agentId: 'agent.aiot.assistant',
      remoteSessionId: 'session.aiot.voice',
      text: 'Turn on the lights',
    })).resolves.toBe('agents reply');

    const sessionInput = createSession.mock.calls[0]?.[1];
    expect(sessionInput).toMatchObject({
      entrySurface: 'pc',
      sessionKind: 'assistant',
      title: 'Living room assistant',
    });
    expect(sessionInput.payloadHash).toBe(`sha256:${sha256Hash(JSON.stringify({
      sessionKind: 'assistant',
      entrySurface: 'pc',
      title: 'Living room assistant',
    }))}`);

    const turnInput = sendChatSync.mock.calls[0]?.[2];
    expect(turnInput).toMatchObject({
      content: 'Turn on the lights',
      contentType: 'text/plain',
      turnMode: 'interactive',
    });
    expect(turnInput.clientRequestId).toBe(turnInput.idempotencyKey);
    expect(turnInput.payloadHash).toBe(`sha256:${sha256Hash(JSON.stringify({
      content: 'Turn on the lights',
      contentType: 'text/plain',
      requestedModelId: null,
      driveRefs: [],
    }))}`);
  });

  it('uses sdkwork-agents dialogue port when configured', async () => {
    const service = createAiotAgentService({
      agentsDialoguePort: {
        configured: true,
        resolveAgentId: () => 'agent.aiot.assistant',
        createRemoteSession: vi.fn().mockResolvedValue('remote-session-1'),
        sendChat: vi.fn().mockResolvedValue('agents reply'),
      },
      aiotClient: {
        iot: { devices: { commands: { create: vi.fn() }, events: { list: vi.fn() } } },
      } as never,
    });

    const session = service.createSession('dev-1');
    const reply = await service.sendMessage({
      deviceId: 'dev-1',
      sessionId: session.id,
      text: '打开客厅灯',
    });

    expect(reply.content).toBe('agents reply');
    expect(reply.status).toBe('completed');
  });

  it('falls back to device assistant.chat when sdkwork-agents fails', async () => {
    const create = vi.fn().mockResolvedValue({
      accepted: true,
      resourceId: 'cmd-fallback',
      status: 'accepted',
    });
    const list = vi.fn().mockResolvedValue({
      items: [{
        payload: {
          commandId: 'cmd-fallback',
          result: { resultPayload: { text: 'device fallback reply' } },
          status: 'completed',
        },
      }],
      pageInfo: { page: 1, pageSize: 20, total: 1, hasMore: false },
    });

    const service = createAiotAgentService({
      agentsDialoguePort: {
        configured: true,
        resolveAgentId: () => 'agent.aiot.assistant',
        createRemoteSession: vi.fn().mockResolvedValue('remote-session-1'),
        sendChat: vi.fn().mockRejectedValue(new Error('agents offline')),
      },
      aiotClient: {
        iot: {
          devices: {
            commands: {
              create,
              retrieve: vi.fn().mockResolvedValue({
                commandId: 'cmd-fallback',
                deviceId: 'dev-1',
                result: { resultPayload: { text: 'device fallback reply' } },
                status: 'completed',
              }),
            },
            events: { list },
          },
        },
      } as never,
    });

    const session = service.createSession('dev-1');
    const reply = await service.sendMessage({
      deviceId: 'dev-1',
      sessionId: session.id,
      text: '打开客厅灯',
    });

    expect(reply.content).toBe('device fallback reply');
    expect(create).toHaveBeenCalled();
  });

  it('marks assistant messages failed when device returns no reply payload', async () => {
    const service = createAiotAgentService({
      aiotClient: {
        iot: {
          devices: {
            commands: {
              create: vi.fn().mockResolvedValue({
                accepted: true,
                resourceId: 'cmd-empty',
                status: 'accepted',
              }),
              retrieve: vi.fn().mockResolvedValue({
                commandId: 'cmd-empty',
                deviceId: 'dev-1',
                result: {},
                status: 'completed',
              }),
            },
            events: {
              list: vi.fn().mockResolvedValue({ items: [], pageInfo: { page: 1, pageSize: 20, total: 0, hasMore: false } }),
            },
          },
        },
      } as never,
    });

    const session = service.createSession('dev-1');
    await expect(
      service.sendMessage({
        deviceId: 'dev-1',
        sessionId: session.id,
        text: '打开客厅灯',
      }),
    ).rejects.toThrow('assistant.chat');

    const messages = service.getMessages(session.id);
    expect(messages[1]?.status).toBe('failed');
  });

  it('marks assistant messages failed when command execution fails', async () => {
    const service = createAiotAgentService({
      aiotClient: {
        iot: {
          devices: {
            commands: {
              create: vi.fn().mockRejectedValue(new Error('offline')),
            },
          },
        },
      } as never,
    });

    const session = service.createSession('dev-1');
    await expect(
      service.sendMessage({
        deviceId: 'dev-1',
        sessionId: session.id,
        text: '打开客厅灯',
      }),
    ).rejects.toThrow('offline');

    const messages = service.getMessages(session.id);
    expect(messages).toHaveLength(2);
    expect(messages[1]?.role).toBe('assistant');
    expect(messages[1]?.status).toBe('failed');
    expect(messages[1]?.content).toContain('offline');
  });
});

describe('aiot-app-core voice dialogue service', () => {
  it('prefers online device speak over cloud TTS', async () => {
    const speakOnDevice = vi.fn().mockResolvedValue(undefined);
    const speakViaCloud = vi.fn().mockResolvedValue(undefined);

    const voiceService = {
      isCloudVoiceConfigured: () => true,
      isListening: () => false,
      listVoiceDevices: vi.fn().mockResolvedValue([
        { deviceId: 'dev-1', displayName: 'Speaker', online: true, status: 'online' },
      ]),
      speakOnDevice,
      speakLocally: vi.fn(),
      speakViaCloud,
      startListening: vi.fn(),
      stopListening: vi.fn(),
    };

    const agentService = {
      createSession: vi.fn().mockReturnValue({ id: 'local-session' }),
      getMessages: vi.fn().mockReturnValue([]),
      getSessions: vi.fn().mockReturnValue([]),
      getToolCalls: vi.fn().mockReturnValue([]),
      sendMessage: vi.fn().mockResolvedValue({
        content: 'hello from agent',
        createdAt: '2026-01-01T00:00:00Z',
        id: 'assistant-1',
        role: 'assistant',
        sessionId: 'local-session',
        status: 'completed',
      }),
    };

    const dialogue = createAiotVoiceDialogueService({
      agentService: agentService as never,
      agentsDialoguePort: { configured: true, resolveAgentId: () => 'agent-1', createRemoteSession: vi.fn(), sendChat: vi.fn() },
      voiceDialoguePort: { configured: true, synthesize: vi.fn(), transcribe: vi.fn() },
      voiceService: voiceService as never,
    });

    await dialogue.runDialogueTurn('打开客厅灯');
    expect(speakOnDevice).toHaveBeenCalledWith('dev-1', 'hello from agent', expect.any(String));
    expect(speakViaCloud).not.toHaveBeenCalled();
  });

  it('invokes onDialogueComplete after auto-run listen turn', async () => {
    const onDialogueComplete = vi.fn();
    const agentService = {
      createSession: vi.fn().mockReturnValue({ id: 'local-session' }),
      getMessages: vi.fn().mockReturnValue([]),
      getSessions: vi.fn().mockReturnValue([]),
      getToolCalls: vi.fn().mockReturnValue([]),
      sendMessage: vi.fn().mockResolvedValue({
        content: 'auto reply',
        createdAt: '2026-01-01T00:00:00Z',
        id: 'assistant-1',
        role: 'assistant',
        sessionId: 'local-session',
        status: 'completed',
      }),
    };

    const voiceService = {
      isCloudVoiceConfigured: () => false,
      isListening: () => false,
      listVoiceDevices: vi.fn().mockResolvedValue([]),
      speakOnDevice: vi.fn(),
      speakLocally: vi.fn().mockResolvedValue(undefined),
      speakViaCloud: vi.fn(),
      startListening: vi.fn(async (onResult) => {
        await onResult('打开灯', true);
      }),
      stopListening: vi.fn(),
    };

    const dialogue = createAiotVoiceDialogueService({
      agentService: agentService as never,
      voiceService: voiceService as never,
    });

    await dialogue.startListening(vi.fn(), {
      autoRunDialogue: true,
      onDialogueComplete,
    });

    expect(onDialogueComplete).toHaveBeenCalledWith('auto reply');
  });

  it('discards stale replies and starts a fresh session after the device changes', async () => {
    let resolveFirstReply: ((value: { content: string }) => void) | undefined;
    const firstReply = new Promise<{ content: string }>((resolve) => {
      resolveFirstReply = resolve;
    });
    const speakOnDevice = vi.fn().mockResolvedValue(undefined);
    const stopListening = vi.fn();
    const createSession = vi.fn()
      .mockReturnValueOnce({ id: 'session-device-a' })
      .mockReturnValueOnce({ id: 'session-device-b' });
    const sendMessage = vi.fn()
      .mockReturnValueOnce(firstReply)
      .mockResolvedValueOnce({ content: 'device b reply' });
    const dialogue = createAiotVoiceDialogueService({
      agentService: {
        createSession,
        getMessages: vi.fn().mockReturnValue([]),
        getSessions: vi.fn().mockReturnValue([]),
        getToolCalls: vi.fn().mockReturnValue([]),
        sendMessage,
      } as never,
      voiceService: {
        isCloudVoiceConfigured: () => false,
        isListening: () => false,
        listVoiceDevices: vi.fn().mockResolvedValue([
          { deviceId: 'device-a', displayName: 'A', online: true, status: 'online' },
          { deviceId: 'device-b', displayName: 'B', online: true, status: 'online' },
        ]),
        speakOnDevice,
        speakLocally: vi.fn(),
        speakViaCloud: vi.fn(),
        startListening: vi.fn(),
        stopListening,
      } as never,
    });

    dialogue.selectDevice('device-a');
    const staleTurn = dialogue.runDialogueTurn('hello');
    await vi.waitFor(() => expect(sendMessage).toHaveBeenCalledTimes(1));
    dialogue.selectDevice('device-b');
    resolveFirstReply?.({ content: 'stale device a reply' });

    await expect(staleTurn).rejects.toMatchObject({ name: 'AbortError' });
    expect(stopListening).toHaveBeenCalledTimes(2);
    expect(speakOnDevice).not.toHaveBeenCalled();
    expect((await dialogue.getCatalog()).lastAssistantReply).toBe('');

    await expect(dialogue.runDialogueTurn('hello again')).resolves.toBe('device b reply');
    expect(createSession).toHaveBeenNthCalledWith(1, 'device-a', 'AIoT 语音对话');
    expect(createSession).toHaveBeenNthCalledWith(2, 'device-b', 'AIoT 语音对话');
    expect(sendMessage).toHaveBeenNthCalledWith(2, expect.objectContaining({
      deviceId: 'device-b',
      sessionId: 'session-device-b',
    }));
    expect(speakOnDevice).toHaveBeenCalledWith('device-b', 'device b reply', 'session-device-b');
  });

  it('ignores an outdated device list response after device selection changes', async () => {
    let resolveOutdated: ((devices: Array<{ deviceId: string; displayName: string; online: boolean; status: string }>) => void) | undefined;
    const outdatedDevices = new Promise<Array<{ deviceId: string; displayName: string; online: boolean; status: string }>>((resolve) => {
      resolveOutdated = resolve;
    });
    const listVoiceDevices = vi.fn()
      .mockReturnValueOnce(outdatedDevices)
      .mockResolvedValueOnce([
        { deviceId: 'device-b', displayName: 'B', online: true, status: 'online' },
      ]);
    const dialogue = createAiotVoiceDialogueService({
      agentService: {
        createSession: vi.fn(),
        getMessages: vi.fn(),
        getSessions: vi.fn(),
        getToolCalls: vi.fn(),
        sendMessage: vi.fn(),
      } as never,
      voiceService: {
        isCloudVoiceConfigured: () => false,
        isListening: () => false,
        listVoiceDevices,
        speakOnDevice: vi.fn(),
        speakLocally: vi.fn(),
        speakViaCloud: vi.fn(),
        startListening: vi.fn(),
        stopListening: vi.fn(),
      } as never,
    });

    const outdatedCatalog = dialogue.getCatalog();
    dialogue.selectDevice('device-b');
    const latestCatalog = await dialogue.getCatalog();
    resolveOutdated?.([
      { deviceId: 'device-a', displayName: 'A', online: true, status: 'online' },
    ]);
    await outdatedCatalog;

    expect(latestCatalog.selectedDeviceId).toBe('device-b');
    expect(latestCatalog.devices.map((device) => device.deviceId)).toEqual(['device-b']);
  });
});

describe('aiot-app-core voice capture cleanup', () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it('stops recording, clears its timer, and releases every media track', async () => {
    vi.useFakeTimers();
    const stopTrack = vi.fn();
    const stream = { getTracks: () => [{ stop: stopTrack }] } as unknown as MediaStream;
    vi.stubGlobal('navigator', { mediaDevices: { getUserMedia: vi.fn().mockResolvedValue(stream) } });
    let recorder: FakeMediaRecorder;
    class FakeMediaRecorder {
      mimeType = 'audio/webm';
      state: RecordingState = 'inactive';
      ondataavailable: ((event: { data: Blob }) => void) | null = null;
      onstop: (() => void) | null = null;
      constructor() {
        recorder = this;
      }
      start() {
        this.state = 'recording';
      }
      stop() {
        this.state = 'inactive';
        this.onstop?.();
      }
    }
    vi.stubGlobal('MediaRecorder', FakeMediaRecorder);
    const transcribe = vi.fn().mockResolvedValue({ text: 'unused' });
    const service = createAiotVoiceService({
      aiotClient: {} as never,
      speechRecognition: null,
      speechSynthesis: null,
      voiceDialoguePort: {
        configured: true,
        synthesize: vi.fn(),
        transcribe,
      },
    });

    await service.startListening(vi.fn(), { maxRecordingMs: 30_000 });
    expect(service.isListening()).toBe(true);
    service.stopListening();
    service.stopListening();

    expect(recorder!.state).toBe('inactive');
    expect(stopTrack).toHaveBeenCalledTimes(1);
    expect(vi.getTimerCount()).toBe(0);
    expect(transcribe).not.toHaveBeenCalled();
  });

  it('releases a media stream that arrives after listening was cancelled', async () => {
    let resolveStream!: (stream: MediaStream) => void;
    const getUserMedia = vi.fn(() => new Promise<MediaStream>((resolve) => {
      resolveStream = resolve;
    }));
    vi.stubGlobal('navigator', { mediaDevices: { getUserMedia } });
    vi.stubGlobal('MediaRecorder', class {});
    const service = createAiotVoiceService({
      aiotClient: {} as never,
      speechRecognition: null,
      speechSynthesis: null,
      voiceDialoguePort: {
        configured: true,
        synthesize: vi.fn(),
        transcribe: vi.fn(),
      },
    });

    const pending = service.startListening(vi.fn());
    service.stopListening();
    const stopTrack = vi.fn();
    resolveStream({ getTracks: () => [{ stop: stopTrack }] } as unknown as MediaStream);
    await pending;

    expect(stopTrack).toHaveBeenCalledTimes(1);
    expect(service.isListening()).toBe(false);
  });
});

describe('aiot-app-core voice playback cleanup', () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  function createPlaybackHarness() {
    const audios: FakeAudio[] = [];
    class FakeAudio {
      onended: (() => void) | null = null;
      onerror: (() => void) | null = null;
      paused = false;
      removedSource = false;
      unloaded = false;
      constructor(public src: string) {
        audios.push(this);
      }
      play() {
        return Promise.resolve();
      }
      pause() {
        this.paused = true;
      }
      removeAttribute(name: string) {
        if (name === 'src') {
          this.removedSource = true;
        }
      }
      load() {
        this.unloaded = true;
      }
    }
    vi.stubGlobal('window', {});
    vi.stubGlobal('Audio', FakeAudio);
    const service = createAiotVoiceService({
      aiotClient: {} as never,
      speechRecognition: null,
      speechSynthesis: null,
      voiceDialoguePort: {
        configured: true,
        synthesize: vi.fn().mockResolvedValue({ audioUrl: '/tts/reply.mp3' }),
        transcribe: vi.fn(),
      },
    });
    return { audios, service };
  }

  it('releases the audio element after playback ends', async () => {
    const { audios, service } = createPlaybackHarness();

    const pending = service.speakViaCloud('hello');
    await vi.waitFor(() => expect(audios).toHaveLength(1));
    audios[0]?.onended?.();
    await pending;

    expect(audios[0]).toMatchObject({
      onended: null,
      onerror: null,
      paused: true,
      removedSource: true,
      unloaded: true,
    });
  });

  it('releases the audio element when playback fails', async () => {
    const { audios, service } = createPlaybackHarness();
    vi.spyOn(Audio.prototype, 'play').mockRejectedValue(new Error('autoplay blocked'));

    await expect(service.speakViaCloud('hello')).rejects.toThrow('autoplay blocked');

    expect(audios).toHaveLength(1);
    expect(audios[0]).toMatchObject({ paused: true, removedSource: true, unloaded: true });
  });

  it('times out stalled playback and releases its media resources', async () => {
    vi.useFakeTimers();
    const { audios, service } = createPlaybackHarness();

    const pending = service.speakViaCloud('hello');
    const assertion = expect(pending).rejects.toThrow('timed out');
    await vi.advanceTimersByTimeAsync(60_000);
    await assertion;

    expect(audios[0]).toMatchObject({ paused: true, removedSource: true, unloaded: true });
    expect(vi.getTimerCount()).toBe(0);
  });

  it('times out local speech and clears utterance handlers', async () => {
    vi.useFakeTimers();
    let utterance!: FakeUtterance;
    class FakeUtterance {
      onend: (() => void) | null = null;
      onerror: (() => void) | null = null;
      lang = '';
      constructor(public text: string) {
        utterance = this;
      }
    }
    const speechSynthesis = { cancel: vi.fn(), speak: vi.fn() };
    vi.stubGlobal('window', { speechSynthesis });
    vi.stubGlobal('SpeechSynthesisUtterance', FakeUtterance);
    const service = createAiotVoiceService({
      aiotClient: {} as never,
      speechRecognition: null,
      speechSynthesis: speechSynthesis as never,
    });

    const pending = service.speakLocally('hello');
    await vi.advanceTimersByTimeAsync(60_000);
    await pending;

    expect(speechSynthesis.cancel).toHaveBeenCalledTimes(1);
    expect(utterance).toMatchObject({ onend: null, onerror: null });
    expect(vi.getTimerCount()).toBe(0);
  });

  it('cancels local speech when listening stops', async () => {
    vi.useFakeTimers();
    let utterance!: FakeUtterance;
    class FakeUtterance {
      onend: (() => void) | null = null;
      onerror: (() => void) | null = null;
      lang = '';
      constructor(public text: string) {
        utterance = this;
      }
    }
    const speechSynthesis = { cancel: vi.fn(), speak: vi.fn() };
    vi.stubGlobal('window', { speechSynthesis });
    vi.stubGlobal('SpeechSynthesisUtterance', FakeUtterance);
    const service = createAiotVoiceService({
      aiotClient: {} as never,
      speechRecognition: null,
      speechSynthesis: speechSynthesis as never,
    });

    const pending = service.speakLocally('hello');
    service.stopListening();
    await pending;

    expect(speechSynthesis.cancel).toHaveBeenCalledTimes(2);
    expect(utterance).toMatchObject({ onend: null, onerror: null });
    expect(vi.getTimerCount()).toBe(0);
  });

  it('aborts superseded playback when listening stops', async () => {
    const { audios, service } = createPlaybackHarness();

    const first = service.speakViaCloud('first reply');
    const second = service.speakViaCloud('second reply');
    await expect(first).rejects.toMatchObject({ name: 'AbortError' });
    service.stopListening();
    await expect(second).rejects.toMatchObject({ name: 'AbortError' });

    expect(audios).toHaveLength(2);
    expect(audios.every((audio) => audio.paused && audio.removedSource && audio.unloaded)).toBe(true);
  });
});

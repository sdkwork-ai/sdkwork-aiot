import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import '@testing-library/jest-dom/vitest';
import { describe, expect, it, vi } from 'vitest';

import { SdkworkVoicePage, type SdkworkVoiceCatalog } from '../src';

function createCatalog(selectedDeviceId: string): SdkworkVoiceCatalog {
  return {
    agentsConfigured: true,
    devices: [
      { deviceId: 'device-a', displayName: 'Speaker A', online: true, status: 'online' },
      { deviceId: 'device-b', displayName: 'Speaker B', online: true, status: 'online' },
    ],
    isListening: false,
    isSpeaking: false,
    lastAssistantReply: '',
    selectedDeviceId,
    transcript: '',
    voiceConfigured: true,
  };
}

describe('sdkwork-aiot-pc-console-voice page', () => {
  it('keeps the latest device selection when an older catalog request settles', async () => {
    let resolveOutdated: ((catalog: SdkworkVoiceCatalog) => void) | undefined;
    const outdatedCatalog = new Promise<SdkworkVoiceCatalog>((resolve) => {
      resolveOutdated = resolve;
    });
    let selectedDeviceId = 'device-a';
    const getCatalog = vi.fn()
      .mockResolvedValueOnce(createCatalog('device-a'))
      .mockReturnValueOnce(outdatedCatalog)
      .mockImplementationOnce(async () => createCatalog(selectedDeviceId));
    const service = {
      getCatalog,
      runDialogueTurn: vi.fn(),
      selectDevice: vi.fn((deviceId: string | null) => {
        selectedDeviceId = deviceId ?? '';
      }),
      speakSelected: vi.fn(),
      startListening: vi.fn(),
      stopListening: vi.fn(),
    };

    render(<SdkworkVoicePage service={service} />);

    const speakerA = await screen.findByRole('button', { name: /speaker a/i });
    const speakerB = screen.getByRole('button', { name: /speaker b/i });
    fireEvent.click(speakerB);
    fireEvent.click(speakerA);

    await waitFor(() => expect(speakerA).toHaveClass('border-cyan-500'));
    await act(async () => {
      resolveOutdated?.(createCatalog('device-b'));
      await outdatedCatalog;
    });

    expect(speakerA).toHaveClass('border-cyan-500');
    expect(speakerB).not.toHaveClass('border-cyan-500');
  });

  it('ignores an outdated catalog error after a newer refresh succeeds', async () => {
    let rejectOutdated: ((error: Error) => void) | undefined;
    const outdatedCatalog = new Promise<SdkworkVoiceCatalog>((_resolve, reject) => {
      rejectOutdated = reject;
    });
    const getCatalog = vi.fn()
      .mockResolvedValueOnce(createCatalog('device-a'))
      .mockReturnValueOnce(outdatedCatalog)
      .mockResolvedValueOnce(createCatalog('device-b'));
    const service = {
      getCatalog,
      runDialogueTurn: vi.fn(),
      selectDevice: vi.fn(),
      speakSelected: vi.fn(),
      startListening: vi.fn(),
      stopListening: vi.fn(),
    };

    render(<SdkworkVoicePage service={service} />);

    const speakerA = await screen.findByRole('button', { name: /speaker a/i });
    const speakerB = screen.getByRole('button', { name: /speaker b/i });
    fireEvent.click(speakerB);
    fireEvent.click(speakerB);
    await waitFor(() => expect(speakerB).toHaveClass('border-cyan-500'));
    await act(async () => {
      rejectOutdated?.(new Error('outdated catalog failure'));
      await outdatedCatalog.catch(() => undefined);
    });

    expect(screen.getByRole('button', { name: /speaker a/i })).toBeInTheDocument();
    expect(screen.queryByText('outdated catalog failure')).not.toBeInTheDocument();
  });
});

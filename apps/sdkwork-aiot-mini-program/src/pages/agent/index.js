const api = require('../../services/aiot-api');

Page({
  data: {
    devices: [],
    draft: '',
    selectedDeviceId: '',
    messages: [],
    sessionId: '',
    isSending: false,
  },
  onShow() {
    const generation = (this.requestGeneration || 0) + 1;
    this.requestGeneration = generation;
    api.listDevices().then((response) => {
      if (generation !== this.requestGeneration) {
        return;
      }
      const devices = Array.isArray(response.data?.items) ? response.data.items : [];
      const currentDeviceId = this.data.selectedDeviceId;
      const selectedDevice = devices.find((device) => (device.deviceId || device.id) === currentDeviceId);
      const selectedDeviceId = selectedDevice ? currentDeviceId : (devices[0] ? (devices[0].deviceId || devices[0].id) : '');
      this.setData({
        devices,
        selectedDeviceId,
        sessionId: selectedDeviceId ? `agent-${selectedDeviceId}` : '',
        ...(selectedDeviceId !== currentDeviceId ? { messages: [], isSending: false } : {}),
      });
    }).catch((error) => {
      if (generation !== this.requestGeneration) {
        return;
      }
      wx.showToast({
        title: error instanceof Error ? error.message : '设备列表加载失败',
        icon: 'none',
      });
    });
  },
  onInput(event) {
    this.setData({ draft: event.detail.value });
  },
  onDeviceChange(event) {
    const index = Number(event.detail.value);
    const device = this.data.devices[index];
    const selectedDeviceId = device ? (device.deviceId || device.id) : '';
    this.requestGeneration = (this.requestGeneration || 0) + 1;
    this.pollController?.abort();
    this.pollController = undefined;
    this.setData({
      selectedDeviceId,
      sessionId: selectedDeviceId ? `agent-${selectedDeviceId}` : '',
      messages: [],
      isSending: false,
    });
  },
  onUnload() {
    this.requestGeneration = (this.requestGeneration || 0) + 1;
    this.pollController?.abort();
    this.pollController = undefined;
  },
  onSend() {
    const text = this.data.draft.trim();
    if (!text || !this.data.selectedDeviceId || this.data.isSending) {
      return;
    }

    const generation = (this.requestGeneration || 0) + 1;
    this.requestGeneration = generation;
    const deviceId = this.data.selectedDeviceId;
    const sessionId = this.data.sessionId;
    const controller = new AbortController();
    this.pollController = controller;
    const userMessage = {
      id: `user-${Date.now()}`,
      role: 'user',
      content: text,
    };
    const nextMessages = [...this.data.messages, userMessage];
    this.setData({ messages: nextMessages, draft: '', isSending: true });

    api.sendAgentChat(deviceId, text, sessionId, { signal: controller.signal })
      .then(async (response) => {
        if (generation !== this.requestGeneration) {
          return;
        }
        const commandId = response.data?.commandId;
        if (!commandId) {
          throw new Error('命令未接受');
        }
        const completed = await api.pollCommandResult(deviceId, commandId, { signal: controller.signal });
        if (generation !== this.requestGeneration) {
          return;
        }
        if (!completed) {
          throw new Error('智能体响应超时');
        }
        const result = completed.resultPayload;
        const assistantText = typeof result === 'object' && result
          ? (result.text || result.reply || result.message || JSON.stringify(result))
          : String(result ?? '智能体已完成处理');
        this.setData({
          messages: [
            ...nextMessages,
            {
              id: `assistant-${Date.now()}`,
              role: 'assistant',
              content: String(assistantText),
            },
          ],
          isSending: false,
        });
      })
      .catch((error) => {
        if (generation !== this.requestGeneration || error?.name === 'AbortError') {
          return;
        }
        wx.showToast({
          title: error instanceof Error ? error.message : '智能体消息发送失败',
          icon: 'none',
        });
        this.setData({ isSending: false });
      })
      .finally(() => {
        if (generation === this.requestGeneration && this.pollController === controller) {
          this.pollController = undefined;
        }
      });
  },
});

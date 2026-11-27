const { getAiotAppSdkClient } = require('../sdk/aiot-app-sdk-client');

function createCommandIdempotencyKey() {
  const randomPart = Math.random().toString(36).slice(2);
  return `aiot-cmd-${Date.now().toString(36)}-${randomPart}`;
}

function getClient() {
  return getAiotAppSdkClient();
}

module.exports = {
  listDevices() {
    return getClient().iot.devicesList();
  },
  sendSpeakCommand(deviceId, text, options = {}) {
    return getClient().iot.devicesCommandsCreate(deviceId, {
      capabilityName: 'audio.playback',
      commandName: 'speak',
      payload: { text, lang: 'zh-CN' },
    }, createCommandIdempotencyKey(), options);
  },
  sendAgentChat(deviceId, text, sessionId, options = {}) {
    return getClient().iot.devicesCommandsCreate(deviceId, {
      capabilityName: 'assistant',
      commandName: 'chat',
      payload: { text, lang: 'zh-CN' },
      ...(sessionId ? { sessionId } : {}),
    }, createCommandIdempotencyKey(), options);
  },
  pollCommandResult(deviceId, commandId, options = {}) {
    return getClient().iot.pollCommandResult(deviceId, commandId, options);
  },
};

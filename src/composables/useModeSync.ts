import { onBeforeUnmount, onMounted, ref } from 'vue'
import { useModeStore } from '../stores/mode'
import { connectMqtt, disconnectMqtt, emitMockModeSync, subscribeModeSync, subscribeRefereeMessages } from '../services/mqttBridge'
import { readFromStorage, writeToStorage } from '../utils/storage'

const OFFICIAL_HOST = '192.168.12.1'
const LOCAL_HOST = '127.0.0.1'
const DEFAULT_HOST = OFFICIAL_HOST
const DEFAULT_PORT = 3333
const STORAGE_KEY = 'hero-deploy-mqtt-endpoint'
const DEFAULT_ROBOT_ID = '1'
const ROBOT_ROLE_STORAGE_KEY = 'hero-deploy-mqtt-robot-role'
const CUSTOM_ROBOT_ID_STORAGE_KEY = 'hero-deploy-mqtt-custom-robot-id'
const CONNECT_CONFIRM_TIMEOUT_MS = 2200
const CONNECT_POLL_INTERVAL_MS = 100

export interface RobotRoleOption {
  label: string
  value: string
}

export const robotRoleOptions: RobotRoleOption[] = [
  { label: '红方英雄 (ID 1)', value: '1' },
  { label: '红方工程 (ID 2)', value: '2' },
  { label: '红方步兵 (ID 3)', value: '3' },
  { label: '红方步兵 (ID 4)', value: '4' },
  { label: '红方步兵 (ID 5)', value: '5' },
  { label: '红方无人机 (ID 6)', value: '6' },
  { label: '红方哨兵 (ID 7)', value: '7' },
  { label: '红方飞镖 (ID 8)', value: '8' },
  { label: '红方雷达 (ID 9)', value: '9' },
  { label: '蓝方英雄 (ID 101)', value: '101' },
  { label: '蓝方工程 (ID 102)', value: '102' },
  { label: '蓝方步兵 (ID 103)', value: '103' },
  { label: '蓝方步兵 (ID 104)', value: '104' },
  { label: '蓝方步兵 (ID 105)', value: '105' },
  { label: '蓝方无人机 (ID 106)', value: '106' },
  { label: '蓝方哨兵 (ID 107)', value: '107' },
  { label: '蓝方飞镖 (ID 108)', value: '108' },
  { label: '蓝方雷达 (ID 109)', value: '109' },
]

export function useModeSync() {
  const modeStore = useModeStore()
  const savedEndpoint = readFromStorage<{ host?: string; port?: number }>(STORAGE_KEY)
  const host = ref(savedEndpoint?.host ?? DEFAULT_HOST)
  const port = ref(savedEndpoint?.port ?? DEFAULT_PORT)
  const selectedRobotId = ref(readFromStorage<string>(ROBOT_ROLE_STORAGE_KEY) ?? DEFAULT_ROBOT_ID)
  const customRobotId = ref(readFromStorage<string>(CUSTOM_ROBOT_ID_STORAGE_KEY) ?? '')
  const commandMessage = ref('')

  let unlisten: (() => void) | null = null
  let unlistenReferee: (() => void) | null = null

  onMounted(async () => {
    unlisten = await subscribeModeSync((payload) => {
      modeStore.applyModeSync(payload)
    })
    unlistenReferee = await subscribeRefereeMessages((payload) => {
      modeStore.applyRefereeMessage(payload)
    })
  })

  onBeforeUnmount(() => {
    if (unlisten) {
      unlisten()
      unlisten = null
    }
    if (unlistenReferee) {
      unlistenReferee()
      unlistenReferee = null
    }
  })

  async function handleConnect() {
    try {
      writeToStorage(STORAGE_KEY, { host: host.value, port: port.value })
      writeToStorage(ROBOT_ROLE_STORAGE_KEY, selectedRobotId.value)
      writeToStorage(CUSTOM_ROBOT_ID_STORAGE_KEY, customRobotId.value)
      const normalizedCustomId = customRobotId.value.trim()
      const result = await connectMqtt({
        host: host.value,
        port: port.value,
        clientId: normalizedCustomId || selectedRobotId.value || DEFAULT_ROBOT_ID,
      })
      commandMessage.value = result.message
      const startedAt = Date.now()
      while (Date.now() - startedAt < CONNECT_CONFIRM_TIMEOUT_MS) {
        if (modeStore.mqttConnected) {
          commandMessage.value = `MQTT connected: ${host.value}:${port.value}`
          return
        }
        await new Promise((resolve) => window.setTimeout(resolve, CONNECT_POLL_INTERVAL_MS))
      }
      const failedMessage = `MQTT 连接失败：未收到 broker 确认（${host.value}:${port.value}）`
      commandMessage.value = failedMessage
      throw new Error(failedMessage)
    } catch (error) {
      commandMessage.value = `连接失败: ${String(error)}`
      throw error
    }
  }

  function setMqttEndpoint(nextHost: string, nextPort = DEFAULT_PORT) {
    host.value = nextHost
    port.value = nextPort
    writeToStorage(STORAGE_KEY, { host: host.value, port: port.value })
    commandMessage.value = `MQTT endpoint set: ${host.value}:${port.value}`
  }

  function useLocalMqttEndpoint() {
    setMqttEndpoint(LOCAL_HOST)
  }

  function useOfficialMqttEndpoint() {
    setMqttEndpoint(OFFICIAL_HOST)
  }

  async function handleDisconnect() {
    try {
      const result = await disconnectMqtt()
      commandMessage.value = result.message
      modeStore.resetModeSync()
    } catch (error) {
      commandMessage.value = `断开失败: ${String(error)}`
      throw error
    }
  }

  async function handleMockToggle() {
    try {
      const result = await emitMockModeSync()
      commandMessage.value = result.message
    } catch (error) {
      commandMessage.value = `Mock 发送失败: ${String(error)}`
      throw error
    }
  }

  return {
    host,
    port,
    selectedRobotId,
    customRobotId,
    robotRoleOptions,
    commandMessage,
    handleConnect,
    handleDisconnect,
    handleMockToggle,
    useLocalMqttEndpoint,
    useOfficialMqttEndpoint,
  }
}

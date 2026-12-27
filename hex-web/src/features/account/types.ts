export interface LoginDeviceInfo {
  ssoent: string
  device?: string
  name?: string
  ip?: string
  is_current?: boolean
  is_unusual?: boolean
}

export interface AccountInfoData {
  user_id?: string | number
  user_name: string
  face: string
  level_name: string
  expire: number
  total_size: number
  used_size: number
  ssoent?: string
  login_devices?: LoginDeviceInfo[]
  expires_in?: number
  token_obtained_at?: number
  token_refreshed?: boolean
}

export type EmbyUserNameFields = {
  emby_user_id?: string
  emby_user_name?: string
  display_name?: string
}

export function humanUserName(userID: string | undefined, ...values: Array<string | undefined>): string {
  const normalizedID = userID?.trim()
  return values
    .map(value => value?.trim())
    .find(value => value && value !== normalizedID) || "未知用户"
}

export function humanEmbyUserName(user: EmbyUserNameFields): string {
  return humanUserName(user.emby_user_id, user.emby_user_name, user.display_name)
}

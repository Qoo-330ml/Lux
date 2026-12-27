/**
 * 账号页展示用纯函数。
 */

export function formatSignInText(msg: string, points: number) {
  if (points > 0 && !msg.includes("枫叶")) {
    return `${msg}，获得${points}枫叶`
  }
  return msg
}

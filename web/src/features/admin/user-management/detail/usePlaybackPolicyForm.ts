import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { FormEvent, useEffect, useRef, useState } from "react";
import { api } from "../../../../lib/api/client";
import { queryKeys } from "../../../../lib/api/query-keys";
import type { AdminUser, AdminUserPlaybackPolicy } from "../../../../lib/api/types";

/**
 * 「播放与转码」表单状态：策略草稿、并发上限输入、脏值判断与保存动作。
 * 同时播放上限用字符串保存，便于保留用户输入的空值与非数字中间态。
 */
export function usePlaybackPolicyForm(user: AdminUser, resetToken = 0) {
  const queryClient = useQueryClient();
  const queryKey = queryKeys.adminUserPlaybackPolicy(user.id);
  const policyQuery = useQuery({
    queryKey,
    queryFn: () => api.adminUserPlaybackPolicy(user.id),
  });
  const [draft, setDraftState] = useState<AdminUserPlaybackPolicy | null>(null);
  const [limitDraft, setLimitDraftState] = useState<string | null>(null);
  const [notice, setNotice] = useState("");
  const [error, setError] = useState("");
  const currentPolicy = policyQuery.data?.policy;
  const serverPolicyKey = currentPolicy
    ? `${user.id}:${currentPolicy.canPlay}:${currentPolicy.maxSimultaneousPlaybacks}:${currentPolicy.allowRemux}:${currentPolicy.allowAudioTranscode}:${currentPolicy.allowVideoTranscode}`
    : null;
  const lastServerPolicyKeyRef = useRef<string | null>(serverPolicyKey);

  function setDraft(next: AdminUserPlaybackPolicy) {
    setDraftState(next);
    setNotice("");
    setError("");
  }

  function setLimitDraft(next: string) {
    setLimitDraftState(next);
    setNotice("");
    setError("");
  }

  useEffect(() => {
    setDraftState(null);
    setLimitDraftState(null);
    setNotice("");
    setError("");
  }, [user.id, resetToken]);

  useEffect(() => {
    if (lastServerPolicyKeyRef.current === serverPolicyKey) return;
    const hadPrevious = lastServerPolicyKeyRef.current !== null;
    lastServerPolicyKeyRef.current = serverPolicyKey;
    if (hadPrevious && serverPolicyKey !== null) {
      setDraftState(null);
      setLimitDraftState(null);
    }
  }, [serverPolicyKey]);
  const save = useMutation({
    mutationFn: (policy: AdminUserPlaybackPolicy) => api.updateAdminUserPlaybackPolicy(user.id, policy),
    onSuccess: ({ policy }) => {
      setDraftState(null);
      setLimitDraftState(null);
      setError("");
      setNotice("播放策略已保存。");
      queryClient.setQueryData(queryKey, { policy });
    },
    onError: (cause) => {
      setNotice("");
      setError(cause.message || "播放策略保存失败，请重试。");
    },
  });
  const currentDraft = draft ?? currentPolicy;
  const limitInput = limitDraft ?? (currentPolicy ? String(currentPolicy.maxSimultaneousPlaybacks) : "");
  const parsedLimit = Number(limitInput);
  const validLimit = limitInput.trim() !== "" && Number.isSafeInteger(parsedLimit) && parsedLimit >= 0;
  const updatedDraft = currentDraft && validLimit ? { ...currentDraft, maxSimultaneousPlaybacks: parsedLimit } : currentDraft;
  const hasChanges = updatedDraft != null && currentPolicy != null && (
    updatedDraft.canPlay !== currentPolicy.canPlay
    || updatedDraft.maxSimultaneousPlaybacks !== currentPolicy.maxSimultaneousPlaybacks
    || updatedDraft.allowRemux !== currentPolicy.allowRemux
    || updatedDraft.allowAudioTranscode !== currentPolicy.allowAudioTranscode
    || updatedDraft.allowVideoTranscode !== currentPolicy.allowVideoTranscode
  );

  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!updatedDraft || !validLimit) return;
    setNotice("");
    setError("");
    save.mutate(updatedDraft);
  }

  return {
    policyQuery,
    currentDraft,
    setDraft,
    setLimitDraft,
    limitInput,
    validLimit,
    hasChanges,
    notice,
    error,
    save,
    submit,
  };
}

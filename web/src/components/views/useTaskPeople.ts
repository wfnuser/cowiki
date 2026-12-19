import { useEffect, useMemo, useState } from 'react';
import { listGitHubTaskMembers } from '@/local-api';
import { taskHandle, type TaskItem } from '@/lib/tasks';
import type { PageCommentStore } from '@/lib/page-comment-store';

export type TaskDirectory = Pick<PageCommentStore, 'currentUserId' | 'listMembers'>;

// A handle is an attribution preference, not an authority to read or edit.
// Only the local choice persists; suggestions stay within this Space/view.
export function useTaskPeople(slug: string, storageKey: string, tasks: TaskItem[], directory?: TaskDirectory) {
  const [local, setLocal] = useState(() => {
    try { return taskHandle(localStorage.getItem(storageKey)); } catch { return null; }
  });
  const [github, setGithub] = useState<string[]>([]);
  const [cloud, setCloud] = useState<{ viewer: string | null; members: string[] }>();
  const [loading, setLoading] = useState(false);
  const [failure, setFailure] = useState('');

  useEffect(() => {
    if (!directory) return;
    let active = true;
    directory.listMembers().then(members => {
      if (!active) return;
      const viewer = members.find(member => member.id === directory.currentUserId);
      setCloud({ viewer: taskHandle(viewer?.mention ?? null), members: members.map(member => member.mention) });
    }).catch(() => { /* offline: still allow a local handle */ });
    return () => { active = false; };
  }, [directory]);

  const remember = (handle: string | null) => {
    setLocal(handle);
    setFailure('');
    try {
      if (handle) localStorage.setItem(storageKey, handle);
      else localStorage.removeItem(storageKey);
    } catch { /* usable for this session */ }
  };
  const discover = async () => {
    setLoading(true);
    setFailure('');
    try {
      const result = await listGitHubTaskMembers(slug);
      const handle = taskHandle(result.viewer);
      if (!handle) throw new Error();
      setGithub(result.members);
      remember(handle);
    } catch (error) {
      const reason = error instanceof Error ? error.message : String(error);
      setFailure(reason === 'origin' ? 'origin' : 'github');
    } finally {
      setLoading(false);
    }
  };
  const me = (directory && cloud?.viewer) ?? local;
  const members = useMemo(() => {
    const names = new Set<string>();
    const add = (value: string | null) => {
      const handle = taskHandle(value);
      if (handle) names.add(handle);
    };
    add(me);
    if (directory) cloud?.members.forEach(add);
    github.forEach(add);
    for (const task of tasks) {
      add(task.assignee);
      add(task.assignedBy);
    }
    return [...names];
  }, [me, directory, cloud, github, tasks]);
  return { me, members, remember, discover, loading, failure, linked: Boolean(directory && cloud?.viewer) };
}

export type TaskPeople = ReturnType<typeof useTaskPeople>;

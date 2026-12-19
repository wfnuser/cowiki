import { useState } from 'react';
import { Check, ChevronDown, GitBranch, UserRoundPlus, Users } from 'lucide-react';
import { Popover } from 'radix-ui';
import { useI18n } from '@/lib/I18nContext';
import { taskHandle, type TaskScope } from '@/lib/tasks';
import { cn } from '@/lib/utils';
import type { TaskPeople } from './useTaskPeople';

const panel = 'z-[200] w-64 rounded-lg border border-border bg-panel p-2 text-small text-text shadow-[var(--shadow-popover)]';
const row = 'flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-left hover:bg-bg-hover focus-visible:bg-bg-hover disabled:opacity-50';
const input = 'h-8 min-w-0 flex-1 rounded-md border border-border bg-transparent px-2 text-small';
const action = 'rounded-md bg-accent-soft px-2 text-meta font-medium text-accent disabled:opacity-50';

function Identity({ people }: { people: TaskPeople }) {
  const { t } = useI18n();
  const [value, setValue] = useState(people.me ?? '');
  const handle = taskHandle(value);
  if (people.linked) return <p className="truncate px-2 py-1 text-meta text-text-secondary">{t('My handle')} · @{people.me}</p>;
  return (
    <div className="space-y-1">
      <label className="block px-1 text-meta text-text-secondary">
        {t('My handle')} · {t('This device only')}
      </label>
      <form className="flex gap-1" onSubmit={event => {
        event.preventDefault();
        event.stopPropagation();
        if (handle) people.remember(handle);
      }}>
        <input value={value} onChange={event => setValue(event.target.value)} disabled={people.loading}
          aria-label={t('My handle')} placeholder="@username" autoComplete="off" className={input} />
        <button type="submit" aria-label={t('Save handle')} disabled={!handle || people.loading} className={action}>{t('Save')}</button>
      </form>
      <button type="button" disabled={people.loading} className={cn(row, 'text-meta text-text-secondary')}
        onClick={() => { void people.discover(); }}>
        <GitBranch className="size-3.5" /> {people.loading ? t('Loading…') : t('Load from GitHub')}
      </button>
      {people.failure && <p role="alert" className="px-1 text-meta text-red">{people.failure === 'origin'
        ? t('No GitHub origin. Enter a handle instead.')
        : t('Check gh login and repository access, or enter a handle.')}</p>}
    </div>
  );
}

const scopes = { team: 'Team', mine: 'My tasks', sent: 'Assigned by me', unassigned: 'Unassigned' } as const;

export function TaskAssignee({ people, label, value, by, disabled, onChange }: {
  people: TaskPeople; label: string; value: string | null; by?: string | null;
  disabled?: boolean; onChange: (handle: string | null) => void;
}) {
  const { t } = useI18n();
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState('');
  const candidate = taskHandle(query);
  const choose = (next: string | null) => {
    setOpen(false);
    if (next !== value) onChange(next);
  };
  const search = query.trim().replace(/^@/, '').toLowerCase();
  return (
    <Popover.Root open={open} onOpenChange={next => { setOpen(next); setQuery(''); }}>
      <Popover.Trigger asChild>
        <button type="button" disabled={disabled} aria-label={label}
          title={by ? t('Assigned by @{handle}', { handle: by }) : label}
          className={cn('flex h-[22px] max-w-28 shrink-0 items-center gap-1 rounded-md px-1 text-meta hover:bg-bg-hover hover:text-text',
            value ? 'text-text-secondary' : 'text-text-faint')}>
          {value ? <span className="truncate">@{value}</span> : <UserRoundPlus className="size-3.5" />}
        </button>
      </Popover.Trigger>
      <Popover.Portal>
        <Popover.Content align="end" sideOffset={6} className={panel} aria-label={label}>
          {by && <p className="mb-1 truncate px-1 text-meta text-text-tertiary">{t('Assigned by @{handle}', { handle: by })}</p>}
          {!people.me ? <Identity people={people} /> : (
            <>
              <form className="mb-1 flex gap-1" onSubmit={event => {
                event.preventDefault();
                event.stopPropagation();
                if (candidate) choose(candidate);
              }}>
                <input value={query} onChange={event => setQuery(event.target.value)} aria-label={t('Assignee')}
                  placeholder="@username" autoComplete="off" className={input} />
                <button type="submit" disabled={!candidate} className={action}>{t('Assign')}</button>
              </form>
              <div className="max-h-48 overflow-auto">
                {open && people.members.filter(name => name.includes(search)).map(name => (
                  <button key={name} type="button" className={row} onClick={() => choose(name)}>
                    <span className="truncate">@{name}</span>
                    {value === name && <Check className="ml-auto size-3.5" />}
                  </button>
                ))}
              </div>
              <p className="mt-1 px-1 text-caption text-text-tertiary">{t('Share changes via Space sync.')}</p>
            </>
          )}
          {value && <button type="button" className={cn(row, 'text-text-secondary')} onClick={() => choose(null)}>{t('Unassign')}</button>}
        </Popover.Content>
      </Popover.Portal>
    </Popover.Root>
  );
}

export function TaskFilters({ people, scope, onSelect }: {
  people: TaskPeople; scope: TaskScope; onSelect: (value: TaskScope) => void;
}) {
  const { t } = useI18n();
  return (
    <Popover.Root>
      <Popover.Trigger asChild>
        <button type="button" aria-label={t('Task filters')} title={t('Task filters')}
          className={cn('flex h-7 items-center gap-1.5 rounded-md px-2 text-meta hover:bg-bg-hover',
            scope === 'team' ? 'text-text-secondary' : 'bg-accent-soft text-accent')}>
          <Users className="size-3.5" /> {t(scopes[scope])} <ChevronDown className="size-3" />
        </button>
      </Popover.Trigger>
      <Popover.Portal>
        <Popover.Content align="end" sideOffset={6} className={panel} aria-label={t('Task filters')}>
          {(Object.keys(scopes) as TaskScope[]).map(key => (
            <Popover.Close key={key} asChild>
              <button type="button" disabled={!people.me && (key === 'mine' || key === 'sent')} className={row}
                onClick={() => onSelect(key)}>
                {t(scopes[key])} {key === scope && <Check className="ml-auto size-3.5" />}
              </button>
            </Popover.Close>
          ))}
          <div className="mt-2 border-t border-border-soft pt-2">
            <Identity people={people} key={people.me} />
          </div>
        </Popover.Content>
      </Popover.Portal>
    </Popover.Root>
  );
}

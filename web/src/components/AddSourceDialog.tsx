import { useState } from 'react';
import { CheckCircle2, Sparkles, Type, Link2, FileUp, X } from 'lucide-react';
import { Dialog, DialogContent, DialogHeader, DialogTitle } from '@/components/ui/dialog';
import { Tabs, TabsList, TabsTrigger, TabsContent } from '@/components/ui/tabs';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { Textarea } from '@/components/ui/textarea';
import { ingest } from '../api';
import type { SourceItem } from '../api';
import { isDesktopClient } from '../runtime';
import { chooseSourceFiles, ingestFiles } from '../local-api';
import {
  fileIngestResult,
  fileIngestWarnings,
  mergeImportedSources,
  sourceImportStorageLabel,
  sourceImportProgressLabel,
  sourceReadyLabel,
} from '../lib/source-ingest';
import { agentDisplayName, type AgentKind } from './terminal/terminal-contract';
import { useI18n } from '@/lib/I18nContext';

interface AddSourceDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  branch: string;
  workspaceName: string;
  workspaceSlug: string;
  defaultAgent: AgentKind;
  onImported: () => void;
  onOrganize?: (sources: SourceItem[]) => void;
}

type SourceTab = 'text' | 'url' | 'file';

export function AddSourceDialog({
  open,
  onOpenChange,
  branch,
  workspaceName,
  workspaceSlug,
  defaultAgent,
  onImported,
  onOrganize,
}: AddSourceDialogProps) {
  const { t } = useI18n();
  const desktop = isDesktopClient();
  const [activeTab, setActiveTab] = useState<SourceTab>('url');
  const [content, setContent] = useState('');
  const [selectedFiles, setSelectedFiles] = useState<string[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState('');
  const [warnings, setWarnings] = useState<string[]>([]);
  const [allowLocalTools, setAllowLocalTools] = useState(false);
  const [importedSources, setImportedSources] = useState<SourceItem[]>([]);

  const reset = () => {
    setContent('');
    setSelectedFiles([]);
    setError('');
    setImportedSources([]);
    setWarnings([]);
    setAllowLocalTools(false);
  };

  const handleOpenChange = (isOpen: boolean) => {
    if (!isOpen) reset();
    onOpenChange(isOpen);
  };

  const handleChooseFiles = async () => {
    try {
      const picked = await chooseSourceFiles();
      if (picked.length === 0) return;
      setSelectedFiles((current) => [...new Set([...current, ...picked])]);
      setError('');
    } catch (err) {
      setError(t('Failed to choose files: {error}', { error: err instanceof Error ? err.message : t('Unknown error') }));
    }
  };

  const fileName = (path: string) => path.split(/[\\/]/).pop() || path;

  const handleSubmitFiles = async () => {
    setLoading(true);
    setError('');
    try {
      const outcomes = await ingestFiles(workspaceSlug, selectedFiles, allowLocalTools);
      const result = fileIngestResult(outcomes, t);
      setWarnings((current) => [...new Set([...current, ...fileIngestWarnings(outcomes, t)])]);
      const imported = outcomes.flatMap((outcome) => outcome.source ? [outcome.source] : []);
      if (imported.length) {
        setImportedSources((current) => mergeImportedSources(current, imported));
        onImported();
      }
      if (result.shouldClose) {
        setSelectedFiles([]);
      } else {
        setSelectedFiles(result.remainingFiles);
        setError(result.error);
      }
    } catch (err) {
      setError(t('Failed to add sources: {error}', { error: err instanceof Error ? err.message : t('Unknown error') }));
    } finally {
      setLoading(false);
    }
  };

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (loading) return;
    if (activeTab === 'file') {
      if (selectedFiles.length === 0) return;
      await handleSubmitFiles();
      return;
    }
    if (!content.trim()) return;
    setLoading(true);
    setError('');
    try {
      const source = await ingest(activeTab, content, branch, undefined, workspaceSlug) as SourceItem;
      setImportedSources((current) => mergeImportedSources(current, [source]));
      setContent('');
      onImported();
    } catch (err) {
      setError(t('Failed to add source: {error}', { error: err instanceof Error ? err.message : t('Unknown error') }));
    } finally {
      setLoading(false);
    }
  };

  const canSubmit = activeTab === 'file' ? selectedFiles.length > 0 : !!content.trim();
  const defaultAgentName = agentDisplayName(defaultAgent);
  const localToolsChoice = (
    <label className="flex items-start gap-2 text-xs leading-relaxed text-muted-foreground">
      <input type="checkbox" checked={allowLocalTools} disabled={loading} onChange={(event) => setAllowLocalTools(event.target.checked)} />
      <span>{t('Use installed local tools for images, scanned PDFs and legacy Word files. Requires Tesseract, Poppler or antiword.')}</span>
    </label>
  );

  return (
    <Dialog open={open} onOpenChange={handleOpenChange}>
      <DialogContent className="max-h-[90vh] overflow-y-auto break-words sm:max-w-lg">
        <DialogHeader>
          <DialogTitle>
            {t('Add Source to')}{' '}
            <span className="text-foreground/70 italic">{workspaceName}</span>
          </DialogTitle>
        </DialogHeader>

        {importedSources.length > 0 ? (
          <div className="space-y-5 py-2">
            <div className="flex items-start gap-3 rounded-lg border bg-muted/35 p-4">
              <CheckCircle2 className="mt-0.5 h-5 w-5 shrink-0 text-green" />
              <div className="min-w-0">
                <p className="font-medium">
                  {importedSources.length === 1 ? t('One source imported') : t('{count} sources imported', { count: importedSources.length })}
                </p>
                <p className="mt-1 text-sm text-muted-foreground">
                  {sourceImportStorageLabel(desktop, t)}
                </p>
              </div>
            </div>
            {warnings.length > 0 && (
              <div role="status" className="rounded-lg border bg-muted/35 p-3 text-sm">
                <p className="font-medium">{t('Review extracted content before organizing')}</p>
                <ul className="mt-2 max-h-40 list-disc space-y-2 overflow-y-auto pl-4 text-xs leading-relaxed text-muted-foreground">
                  {warnings.map((warning) => <li key={warning}>{warning}</li>)}
                </ul>
              </div>
            )}
            {error && (
              <div className="rounded-lg border border-red/20 bg-red-soft p-3 text-sm text-red">
                <p className="font-medium">{t('Some files still need attention')}</p>
                <p className="mt-1 text-xs leading-relaxed">{error}</p>
              </div>
            )}
            {desktop && onOrganize && (
              <div>
                <p className="text-sm font-medium">{sourceReadyLabel(defaultAgentName, t)}</p>
                <p className="mt-1 text-xs leading-relaxed text-muted-foreground">
                  {t('This opens an isolated Agent Change. You can review its knowledge edits before merging them into the Current Draft.')}
                </p>
              </div>
            )}
            {error && selectedFiles.length > 0 && localToolsChoice}
            <div className="flex flex-wrap gap-2">
              {error && selectedFiles.length > 0 && (
                <Button
                  type="button"
                  variant="outline"
                  disabled={loading}
                  onClick={() => { void handleSubmitFiles(); }}
                >
                  {loading
                    ? sourceImportProgressLabel('file', selectedFiles.length, t)
                    : selectedFiles.length === 1
                      ? t('Retry {count} failed file', { count: selectedFiles.length })
                      : t('Retry {count} failed files', { count: selectedFiles.length })}
                </Button>
              )}
              {desktop && onOrganize && (
                <Button
                  type="button"
                  onClick={() => {
                    onOrganize(importedSources);
                    handleOpenChange(false);
                  }}
                >
                  <Sparkles className="h-4 w-4" />
                  {t('Open {agent} to organize', { agent: defaultAgentName })}
                </Button>
              )}
              <Button type="button" variant="outline" onClick={() => handleOpenChange(false)}>
                {t('Done')}
              </Button>
            </div>
          </div>
        ) : (
        <form onSubmit={handleSubmit} className="space-y-4">
          <Tabs
            value={activeTab}
            onValueChange={(v) => {
              setActiveTab(v as SourceTab);
              setError('');
            }}
          >
            <TabsList>
              <TabsTrigger value="text">
                <Type className="h-4 w-4" />
                {t('Text')}
              </TabsTrigger>
              <TabsTrigger value="url">
                <Link2 className="h-4 w-4" />
                {t('URL')}
              </TabsTrigger>
              {desktop && (
                <TabsTrigger value="file">
                  <FileUp className="h-4 w-4" />
                  {t('File')}
                </TabsTrigger>
              )}
            </TabsList>

            <TabsContent value="text" className="mt-3">
              <Textarea
                value={content}
                onChange={(e) => setContent(e.target.value)}
                placeholder={t('Paste or type your content here...')}
                rows={8}
              />
            </TabsContent>

            <TabsContent value="url" className="mt-3 space-y-1.5">
              <Input
                type="url"
                value={content}
                onChange={(e) => setContent(e.target.value)}
                placeholder="https://example.com/article"
              />
              <p className="text-xs text-muted-foreground">
                {t('The page is captured as Markdown with its URL and capture time. Codex or Claude can then organize durable knowledge.')}
              </p>
            </TabsContent>

            {desktop && (
              <TabsContent value="file" className="mt-3 space-y-3">
                <Button type="button" variant="outline" onClick={() => { void handleChooseFiles(); }} className="w-full">
                  <FileUp className="h-4 w-4" />
                  {t('Choose files…')}
                </Button>
                {localToolsChoice}
                {selectedFiles.length > 0 && (
                  <ul className="max-h-40 space-y-1 overflow-y-auto rounded-md border p-1.5">
                    {selectedFiles.map((path) => (
                      <li key={path} className="flex items-center justify-between gap-2 rounded px-2 py-1 text-sm hover:bg-muted/50">
                        <span className="truncate">{fileName(path)}</span>
                        <button
                          type="button"
                          onClick={() => setSelectedFiles((current) => current.filter((p) => p !== path))}
                          className="shrink-0 text-muted-foreground hover:text-foreground"
                          aria-label={t('Remove {name}', { name: fileName(path) })}
                        >
                          <X className="h-3.5 w-3.5" />
                        </button>
                      </li>
                    ))}
                  </ul>
                )}
                <p className="text-xs text-muted-foreground">
                  {t('PDF, Word, PowerPoint, and spreadsheet files are converted to text on import. Unsupported formats are reported per file.')}
                </p>
              </TabsContent>
            )}
          </Tabs>

          {error && <p className="text-sm text-red">{error}</p>}

          <Button type="submit" disabled={!canSubmit || loading}>
            {loading
              ? sourceImportProgressLabel(activeTab, selectedFiles.length, t)
              : activeTab === 'file' && selectedFiles.length > 1
                ? t('Add {count} Sources', { count: selectedFiles.length })
                : t('Add Source')}
          </Button>
        </form>
        )}
      </DialogContent>
    </Dialog>
  );
}

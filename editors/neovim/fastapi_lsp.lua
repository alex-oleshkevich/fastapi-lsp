-- Neovim 0.12+ integration. Drop into ~/.config/nvim/after/plugin/fastapi_lsp.lua
-- or your init.lua. Runs alongside pyright — register both.
-- `lsp` is the subcommand; stdio is its default transport (no --stdio flag after `lsp`).
vim.lsp.config('fastapi_lsp', {
  cmd = { 'fastapi-lsp', 'lsp' },
  -- Template filetypes are required: without them template features never attach.
  filetypes = { 'python', 'html', 'htmldjango' },
  root_markers = { 'pyproject.toml', 'fastapi-lsp.toml', '.git' },
  -- Optional initialization options (same keys as the README "Configuration" table):
  -- init_options = {
  --   entrypoint = 'app/main.py',
  --   source_roots = { 'src' },
  --   features = { code_lens = false },
  -- },
})
vim.lsp.enable('fastapi_lsp')

-- Code lenses and inlay hints are opt-in in Neovim; enable them for all buffers.
vim.lsp.codelens.enable(true)
vim.lsp.inlay_hint.enable(true)

-- Note: Neovim 0.12 has no document link UI, so the document-link feature is not visible.

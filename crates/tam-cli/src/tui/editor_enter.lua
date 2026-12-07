-- tam (`[tui] scroll_mode = "nvim"`, see editor.rs): enter, in normal mode
-- in the copy's buffer, types into the agent, as it does from the pane's
-- scroll mode. nvim tells the dashboard at once (a private OSC, which only
-- the dashboard's terminal emulator reads), then quits with `status` (set
-- before this), which the dashboard takes for the same. Anywhere else (a
-- command line, a search, a prompt, visual mode, another buffer) enter is
-- nvim's. Runs as a -c command, the copy's buffer current.
local signal = '\27]tam;type\7'
vim.keymap.set('n', '<CR>', function()
  -- nvim 0.12 writes to its terminal with nvim_ui_send; before, through
  -- the server's stderr, which is the terminal.
  if not pcall(vim.api.nvim_ui_send, signal) then
    pcall(vim.fn.chansend, vim.v.stderr, signal)
  end
  vim.cmd('cquit ' .. status)
end, { buffer = true, desc = 'tam: type into the agent' })

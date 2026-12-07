-- tam (`[tui] scroll_mode = "nvim"`, see editor.rs): nvim was given the
-- copy, the agent's rows with their attributes (SGR sequences, CR LF
-- between rows). Show them in a terminal buffer, which draws the colours,
-- at `start` (set before this: the copy's line on the pane's top row, nil
-- for the end), in normal mode. Runs as a -c command: after the user's
-- config, before VimEnter. No process is behind the terminal.
local copy = vim.api.nvim_get_current_buf()
local path = vim.api.nvim_buf_get_name(copy)
local file = assert(io.open(path, 'rb'))
local data = file:read('*a')
file:close()
local win = vim.api.nvim_get_current_win()

-- Room for every row: a terminal buffer takes 'scrollback' from the
-- global value when it opens.
vim.o.scrollback = 100000
local buf = vim.api.nvim_create_buf(false, true)
vim.api.nvim_win_set_buf(win, buf)
-- No columns before the text: the terminal is as wide as the window, the
-- pane (nvim's terminal does not wrap its rows again when resized).
vim.cmd('setlocal nonumber norelativenumber signcolumn=no foldcolumn=0')
vim.api.nvim_buf_delete(copy, { force = true })
local chan = vim.api.nvim_open_term(buf, {})
-- A TermOpen autocmd may have asked for terminal mode, or less scrollback.
vim.cmd('stopinsert')
vim.bo[buf].scrollback = 100000
-- Named after the copy, as the file was.
vim.api.nvim_buf_set_name(buf, path)

if data ~= '' then
  local tick = vim.b[buf].changedtick
  vim.api.nvim_chan_send(chan, data)
  -- The terminal parses it at once and puts it in the buffer at its next
  -- refresh, all of it in one change: wait for it, when it shows something
  -- (blank rows may change nothing).
  if data:gsub('\27%[[%d;]*m', ''):find('%S') then
    vim.wait(2000, function()
      return vim.b[buf].changedtick ~= tick
    end, 5)
  end
end

-- The last line of text: the terminal's rows below it are blank.
local last = math.max(vim.fn.prevnonblank(vim.api.nvim_buf_line_count(buf)), 1)
local height = vim.api.nvim_win_get_height(win)
local view
if start then
  -- The copy's line `start` is the terminal's, but for the rows above it
  -- wider than the window (from before a resize): the terminal wrapped
  -- each into several lines.
  local cols = vim.api.nvim_win_get_width(win) - vim.fn.getwininfo(win)[1].textoff
  cols = math.max(cols, 1)
  local line, row = 1, 1
  for text in (data .. '\r\n'):gmatch('(.-)\r\n') do
    if row >= start then
      break
    end
    local width = vim.fn.strdisplaywidth((text:gsub('\27%[[%d;]*m', '')))
    line = line + math.max(math.ceil(width / cols), 1)
    row = row + 1
  end
  -- That line on the window's first row, and the cursor as near it as
  -- 'scrolloff' lets it be (at the line, nvim would scroll up).
  local scrolloff = math.min(vim.wo[win].scrolloff, math.floor((height - 1) / 2))
  view = { topline = math.min(line, last), lnum = math.min(line + scrolloff, last), col = 0 }
else
  -- The last line at the bottom of the window, the cursor on it.
  view = { topline = math.max(last - height + 1, 1), lnum = last, col = 0 }
end
vim.api.nvim_win_call(win, function()
  vim.fn.winrestview(view)
end)

-- Terminal mode has nothing to type into: back to normal mode whenever it
-- is entered (`i`, the user's autocmds), and once the startup is over.
vim.api.nvim_create_autocmd('TermEnter', {
  buffer = buf,
  callback = function()
    vim.schedule(function()
      vim.cmd('stopinsert')
    end)
  end,
})
vim.schedule(function()
  vim.cmd('stopinsert')
end)

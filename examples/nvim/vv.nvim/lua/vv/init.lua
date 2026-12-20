--- vv.nvim — live preview of SVG / Typst / PDF inside nvim (pure Lua, no third-party dependencies).
---
--- Opens a split beside the text, renders a PNG at that window's size with `vv --render`, and overlays it via Kitty
--- graphics.
--- `.typ` files are re-rendered on every save (BufWritePost), i.e. live preview, and the preview follows the cursor:
--- the page shown is the one whose text matches the text around the cursor (see `sync_page`). The display layer is term.lua
--- (drawing kitty graphics directly to the outer terminal) and does not depend on external plugins like image.nvim.
---
--- Prerequisites: `vv` on PATH, a terminal with Kitty graphics support (Ghostty / kitty). Under tmux, allow-passthrough on.

local term = require("vv.term")

local M = {}

local config = {
	-- Pixel size of a terminal cell, used only when the terminal doesn't report it (tmux, for one). The PNG is
	-- made at cols×cell_width by rows×cell_height and kitty stretches it over the window's cells, so a ratio that
	-- differs from the real cell's distorts the page. VECVIEW_CELL_PX ("WxH") is read first, as vv itself does.
	cell_width = 10,
	cell_height = 20,
	-- Where the preview goes: a split of the whole editor on the "right", "left", "above" or "below". A split, not
	-- a float, so it doesn't hide the text beside it. `:VVLayout` changes it while running.
	position = "right",
	-- Its share of the editor: of the width for right/left, of the height for above/below. `:VVSize` changes it.
	size = 0.5,
	width = nil, -- Old name for `size` (when the preview was always on the right).
	vv = "vv", -- vv executable name (on PATH).
	-- Follow the cursor in Typst / Markdown sources: show the page holding the text around it.
	sync = true,
}

local state = {
	win = nil,
	buf = nil,
	file = nil, -- absolute path
	-- What vv reads pages and text from: for Typst / Markdown a PDF compiled once per save (see `compile`), else
	-- the file itself.
	source = nil,
	compiling = false,
	watch = nil, -- The `typst watch` process for a Typst source (see start_watch).
	recompile = false, -- Saved again while compiling: compile once more when that ends.
	size_key = "", -- Window size and cell size the current PNG was made for.
	page = 1,
	zoom = 100,
	png = nil,
	image_id = 0xB00B, -- Image ID unique to this plugin.
	rendering = false,
	pending = false, -- A render was asked for while one was running; run it when that one ends.
	good_page = 1, -- The last page that rendered, to fall back to when a page does not exist.
	pages = nil, -- Page count, once known (from `vv --text`).
	texts = nil, -- Each page's text, normalized (see `normalize`), for following the cursor.
	sync_page = nil, -- The page the cursor was last found on. A manual page turn stays until this changes.
	timer = nil,
	cover_timer = nil, -- Polls for floats over the preview while it is open (see check_covered).
	band = "", -- The part of the preview left uncovered by other floats, as last drawn (see visible_rects).
	png_serial = 0, -- Counts PNGs rendered; `sent` is the one the terminal holds.
	sent = -1,
	png_w = 0, -- Pixel size of state.png.
	png_h = 0,
	shown = false, -- state.png holds the current page and has been drawn at least once.
}

local SUPPORTED = { typ = true, svg = true, pdf = true, md = true, markdown = true }
-- Sources whose text can be matched against the pages.
local SYNCABLE = { typ = true, md = true, markdown = true }

local function ext_of(file)
	return (file:match("%.([%w]+)$") or ""):lower()
end

local function is_open()
	return state.win ~= nil and vim.api.nvim_win_is_valid(state.win)
end

-- Image rectangle: 1-based screen cell (row,col) and cell counts (cols,rows). The window's last row is left for
-- the page number.
local function geom()
	local pos = vim.api.nvim_win_get_position(state.win)
	local rows = math.max(1, vim.api.nvim_win_get_height(state.win) - 1)
	return pos[1] + 1, pos[2] + 1, vim.api.nvim_win_get_width(state.win), rows
end

-- Where the image sits on screen. A split moves when windows open or close beside it, with no change in size.
local function place_key()
	local row, col = geom()
	return row .. "," .. col
end

-- Write "page / pages" right-aligned on the preview's last row.
local function show_page_number()
	if not is_open() or not vim.api.nvim_buf_is_valid(state.buf) then
		return
	end
	local w = vim.api.nvim_win_get_width(state.win)
	local h = vim.api.nvim_win_get_height(state.win)
	local label = state.pages and string.format("%d / %d", state.page, state.pages) or tostring(state.page)
	local lines = {}
	for i = 1, h - 1 do
		lines[i] = ""
	end
	lines[h] = string.rep(" ", math.max(0, w - #label - 1)) .. label
	vim.bo[state.buf].modifiable = true
	vim.api.nvim_buf_set_lines(state.buf, 0, -1, false, lines)
	vim.bo[state.buf].modifiable = false
end

-- Width of a float's border on each side (0 or 1).
local function border_width(cfg)
	local b = cfg.border
	if type(b) == "table" then
		for _, ch in ipairs(b) do
			local c = type(ch) == "table" and ch[1] or ch
			if c ~= "" then
				return 1
			end
		end
		return 0
	end
	return (b and b ~= "none" and b ~= "") and 1 or 0
end

-- Kitty draws images above all text, so a float that opens over the preview (which-key's menu, a notification,
-- a command-line popup) would be hidden under the image. Split the image into rectangles no other float lies
-- over: rows covered the same way are grouped, and each uncovered run of columns in a group is one rectangle.
-- Returns a list of { row0, col0, rows, cols } in image cells (0-based).
local function visible_rects()
	local _, _, cols, rows = geom()
	local pos = vim.api.nvim_win_get_position(state.win)
	local top, left = pos[1], pos[2]
	local covers = {}
	for _, w in ipairs(vim.api.nvim_list_wins()) do
		local cfg = vim.api.nvim_win_get_config(w)
		if w ~= state.win and cfg.relative ~= "" and not cfg.hide then
			local p = vim.api.nvim_win_get_position(w)
			local bw = border_width(cfg)
			local t, l = p[1] - top, p[2] - left
			local b = t + vim.api.nvim_win_get_height(w) + 2 * bw
			local r = l + vim.api.nvim_win_get_width(w) + 2 * bw
			if t < rows and b > 0 and l < cols and r > 0 then
				covers[#covers + 1] = { t, l, b, r }
			end
		end
	end
	if #covers == 0 then
		return { { 0, 0, rows, cols } }
	end
	-- Uncovered column runs of each row, as a key so equal rows group.
	local function runs(i)
		local hit = {}
		for _, c in ipairs(covers) do
			if i >= c[1] and i < c[3] then
				for j = math.max(0, c[2]), math.min(cols, c[4]) - 1 do
					hit[j] = true
				end
			end
		end
		local out, s = {}, nil
		for j = 0, cols do
			if j < cols and not hit[j] then
				s = s or j
			elseif s then
				out[#out + 1] = { s, j - s }
				s = nil
			end
		end
		return out
	end
	local rects, open = {}, nil -- open = { key, row0, runs }
	local function close(upto)
		if open then
			for _, run in ipairs(open[3]) do
				rects[#rects + 1] = { open[2], run[1], upto - open[2], run[2] }
			end
		end
	end
	for i = 0, rows - 1 do
		local rs = runs(i)
		local parts = {}
		for _, run in ipairs(rs) do
			parts[#parts + 1] = run[1] .. "+" .. run[2]
		end
		local key = table.concat(parts, ",")
		if not open or open[1] ~= key then
			close(i)
			open = { key, i, rs }
		end
	end
	close(rows)
	return rects
end

local function rects_key(rects)
	local parts = {}
	for _, r in ipairs(rects) do
		parts[#parts + 1] = table.concat(r, ":")
	end
	return table.concat(parts, ";")
end

-- Draw the PNG rendered for this page into the preview: the parts of it no float covers. The PNG is sent once
-- per render; uncovering or covering only moves placements of it.
local function draw()
	if not is_open() or not state.shown then
		return
	end
	local rects = visible_rects()
	state.band = rects_key(rects) .. "@" .. place_key()
	local row, col, c, r = geom()
	if state.sent ~= state.png_serial then
		term.clear(state.image_id)
		term.transmit(state.png, state.image_id)
		state.sent = state.png_serial
	end
	-- Pixel edge of cell boundary k, rounded the same way for both neighbours so pieces meet without a seam.
	local function px(k, cells, size)
		return math.floor(k * size / cells + 0.5)
	end
	term.batch(function()
		term.unplace(state.image_id)
		for i, rect in ipairs(rects) do
			local src
			if rect[3] ~= r or rect[4] ~= c then
				local x0, x1 = px(rect[2], c, state.png_w), px(rect[2] + rect[4], c, state.png_w)
				local y0, y1 = px(rect[1], r, state.png_h), px(rect[1] + rect[3], r, state.png_h)
				src = { x0, y0, x1 - x0, y1 - y0 }
			end
			term.place(state.image_id, i, row + rect[1], col + rect[2], rect[4], rect[3], src)
		end
	end)
end

local POSITIONS = { "right", "below", "left", "above" } -- `:VVLayout` with no argument goes round in this order.
local SPLIT = { right = "right", left = "left", above = "above", below = "below" }

local function vertical()
	return config.position == "right" or config.position == "left"
end

-- The preview's size in cells along the split: columns for right/left, rows for above/below.
local function split_size()
	local frac = math.min(0.9, math.max(0.1, config.size))
	if vertical() then
		return math.max(10, math.floor(vim.o.columns * frac))
	end
	return math.max(4, math.floor((vim.o.lines - vim.o.cmdheight - 1) * frac))
end

-- Open the preview window: a split of the whole editor (win = -1) at `config.position`.
local function open_window()
	state.buf = vim.api.nvim_create_buf(false, true)
	vim.bo[state.buf].bufhidden = "wipe"
	vim.bo[state.buf].filetype = "vvpreview"
	local opts = { split = SPLIT[config.position] or "right", win = -1 }
	if vertical() then
		opts.width = split_size()
	else
		opts.height = split_size()
	end
	state.win = vim.api.nvim_open_win(state.buf, false, opts)
	local wo = vim.wo[state.win]
	wo.number, wo.relativenumber, wo.cursorline, wo.list, wo.spell = false, false, false, false, false
	wo.signcolumn, wo.foldcolumn, wo.statuscolumn, wo.winbar = "no", "0", "", ""
	wo.winfixwidth, wo.winfixheight, wo.winfixbuf = vertical(), not vertical(), true
	-- Remove the trailing '~' so empty cells don't interfere with the image.
	wo.fillchars = "eob: "
end

-- Fit the split to `config.size` again (after the terminal or the setting changed).
local function resize_window()
	if not is_open() then
		return
	end
	if vertical() then
		vim.api.nvim_win_set_width(state.win, split_size())
	else
		vim.api.nvim_win_set_height(state.win, split_size())
	end
end

local function current_size_key()
	local row, col, cols, rows = geom()
	local cell = term.cell_size()
	return table.concat({ cols, rows, cell and cell[1] or "", cell and cell[2] or "" }, ",")
end


-- Render the current page to a PNG with vv --render and draw it into the preview via Kitty.
function M.render()
	if not is_open() or not state.source then
		return
	end
	if state.rendering then
		state.pending = true
		return
	end
	local _, _, cols, rows = geom()
	local cw, ch = config.cell_width, config.cell_height
	local cell = term.cell_size()
	if cell then
		cw, ch = cell[1], cell[2]
	end
	local pw = math.floor(cols * cw)
	local ph = math.floor(rows * ch)
	state.png_w, state.png_h = pw, ph
	state.size_key = current_size_key()
	state.png = state.png or (vim.fn.tempname() .. ".png")
	state.rendering = true

	vim.system({
		config.vv,
		"--render",
		state.source,
		"--size",
		string.format("%dx%d", pw, ph),
		"--page",
		tostring(state.page),
		"--zoom",
		tostring(state.zoom),
		"-o",
		state.png,
	}, { text = true }, function(res)
		vim.schedule(function()
			state.rendering = false
			if state.pending then
				-- Something newer was asked for (a page turn, a save); this result is already stale.
				state.pending = false
				M.render()
				return
			end
			if res.code ~= 0 then
				if state.compiling then
					return -- The PDF was being rewritten as it was read; the compile under way draws again.
				end
				if state.page ~= state.good_page and (res.stderr or ""):find("page out of range", 1, true) then
					-- The page is gone (the document got shorter): go back to the last one that rendered.
					state.page = state.good_page
					show_page_number()
					return
				end
				vim.notify("vv --render failed:\n" .. (res.stderr or ""), vim.log.levels.ERROR)
				return
			end
			if not is_open() then
				return
			end
			state.good_page = state.page
			state.shown = true
			state.png_serial = state.png_serial + 1 -- A new PNG: draw() sends it again.
			show_page_number()
			-- Clear the old frame before drawing the new one (prevents placements piling up under the same ID). Since
			-- updates are infrequent (once per save), a brief flicker during the swap is acceptable.
			draw()
		end)
	end)
end

-- Comparable form of page text and source text: lower case, no white space, no hyphens (so a word hyphenated at a
-- line end still matches, and a line break never matters, in English or Japanese alike).
local function normalize(s)
	return (s:lower():gsub("[%s%-]", ""))
end

-- Compile a Typst / Markdown file once to a temporary PDF (`vv --pdf`) and make it `state.source`, then call
-- `after`. Pages are then drawn and text read from that PDF, so turning a page costs a PDF page render (tens of ms)
-- instead of compiling the whole document again (most of a second for a deck full of photos). Other files are
-- their own source.
local function compile(after)
	local file = state.file
	if not file then
		return
	end
	if not SYNCABLE[ext_of(file)] then
		state.source = file
		return after()
	end
	if state.compiling then
		state.recompile = true
		return
	end
	state.compiling = true
	local out = vim.fn.tempname() .. ".pdf"
	vim.system({ config.vv, "--pdf", file, "-o", out }, { text = true }, function(res)
		vim.schedule(function()
			state.compiling = false
			if state.file ~= file then
				os.remove(out)
				return
			end
			if state.recompile then
				state.recompile = false
				os.remove(out)
				return compile(after)
			end
			if res.code ~= 0 then
				os.remove(out)
				vim.notify("vv: compile failed:\n" .. (res.stderr or ""), vim.log.levels.ERROR)
				return
			end
			local old = state.source
			state.source = out
			if old and old ~= file then
				-- A render may still be reading it.
				vim.defer_fn(function()
					os.remove(old)
				end, 10000)
			end
			after()
		end)
	end)
end

-- The project root typst should use: the nearest folder above the file with typst.toml or .git, as vv itself
-- does, so images given as "/..." resolve. None when TYPST_ROOT is set (typst reads it itself).
local function typst_root(file)
	if vim.env.TYPST_ROOT then
		return nil
	end
	return vim.fs.root(file, { "typst.toml", ".git" })
end

local function stop_watch()
	if state.watch then
		pcall(function()
			state.watch:kill(15)
		end)
		state.watch = nil
	end
	if state.source_watch then
		os.remove(state.source_watch)
		state.source_watch = nil
	end
	state.compiling = false
end

-- For a Typst file, keep `typst watch` running instead of compiling afresh on every save. typst then recompiles
-- only what changed, whenever a file the document uses is saved (an included chapter, a figure too): about 50 ms
-- for a deck full of photos where a fresh `typst compile` takes about 550, most of it reloading fonts and images.
-- It writes a temporary PDF that becomes `state.source`; `on_compiled` runs after every successful compile.
-- Returns false when typst can't be started (then the caller falls back to `compile`).
local function start_watch(on_compiled)
	stop_watch()
	local file = state.file
	local out = vim.fn.tempname() .. ".pdf"
	local cmd = { "typst", "watch" }
	local root = typst_root(file)
	if root then
		vim.list_extend(cmd, { "--root", root })
	end
	vim.list_extend(cmd, { file, out })
	-- typst reports on stderr: "compiling ...", then "compiled successfully in N ms", "compiled with warnings" or
	-- "compiled with errors" followed by the errors.
	local errors, failed = {}, false
	local function on_line(line)
		if line:find("compiled successfully", 1, true) or line:find("compiled with warnings", 1, true) then
			state.compiling, failed = false, false
			state.source = out
			on_compiled()
		elseif line:find("compiled with errors", 1, true) then
			state.compiling, failed, errors = false, true, {}
			vim.defer_fn(function()
				if failed and #errors > 0 then
					vim.notify("typst:\n" .. table.concat(errors, "\n"), vim.log.levels.ERROR)
				end
				failed = false
			end, 200)
		elseif line:find("compiling", 1, true) then
			state.compiling, failed = true, false
		elseif failed and not line:find("^watching ") and not line:find("^writing to ") then
			errors[#errors + 1] = line
		end
	end
	local partial = "" -- Output arrives in chunks that may end mid-line.
	local ok, proc = pcall(vim.system, cmd, {
		text = true,
		stderr = function(_, data)
			if not data then
				return
			end
			vim.schedule(function()
				if state.file ~= file or state.source_watch ~= out then
					return
				end
				local text = partial .. data
				local last = text:match(".*()[\r\n]")
				if not last then
					partial = text
					return
				end
				partial = text:sub(last + 1)
				for line in text:sub(1, last):gsub("\27%[[%d;?]*%a", ""):gmatch("[^\r\n]+") do
					on_line(line)
				end
			end)
		end,
	}, function() end)
	if not ok then
		return false
	end
	state.watch, state.source_watch = proc, out
	return true
end

-- Read every page's text with `vv --text` (pages end with a form feed). Gives the page count too.
local function load_text(on_done)
	local file, source = state.file, state.source
	if not file or not source then
		return
	end
	if not SYNCABLE[ext_of(file)] and ext_of(file) ~= "pdf" then
		state.pages, state.texts = 1, nil -- SVG: always one page, no text.
		return on_done and on_done()
	end
	vim.system({ config.vv, "--text", source }, { text = true }, function(res)
		vim.schedule(function()
			if state.file ~= file then
				return
			end
			if res.code ~= 0 then
				if (res.stderr or ""):find("--text", 1, true) and not state.warned_old then
					state.warned_old = true
					vim.notify("vv: this vv has no --text (0.4.2+); the preview will not follow the cursor", vim.log.levels.WARN)
				end
				return -- A compile error while typing: keep the previous text until the next good save.
			end
			local texts = {}
			for page in (res.stdout or ""):gmatch("([^\f]*)\f") do
				texts[#texts + 1] = normalize(page)
			end
			if #texts == 0 then
				return
			end
			state.pages, state.texts = #texts, texts
			if state.page > state.pages then
				state.page = state.pages
				M.render()
			end
			show_page_number()
			if on_done then
				on_done()
			end
		end)
	end)
end

-- Blank out markup that never reaches the page, keeping every byte's column (each match becomes as many spaces).
local function strip_markup(line)
	local function blank(m)
		return string.rep(" ", #m)
	end
	if line:match("^%s*//") then
		return ""
	end
	line = line:gsub("%s//.*$", blank) -- trailing comment
	line = line:gsub("%$[^$]*%$", blank) -- inline math
	line = line:gsub('"[^"]*"', blank) -- string literals (paths, options)
	line = line:gsub("#[%a_][%w_%-%.]*", blank) -- #function / #variable
	line = line:gsub("[%a_][%w_%-]*%s*:", blank) -- named arguments
	line = line:gsub("<[%w_%-%.:]+>", blank) -- labels
	line = line:gsub("@[%w_%-%.:]+", blank) -- references
	return line
end

-- Pages whose text contains `s` (already normalized). Too short to tell pages apart → none.
local function pages_with(s)
	local out = {}
	if #s < 6 then
		return out
	end
	for p, text in ipairs(state.texts) do
		if text:find(s, 1, true) then
			out[#out + 1] = p
		end
	end
	return out
end

-- Of several candidate pages, the one nearest to the page shown (so a phrase that repeats doesn't jump far).
local function nearest(pages)
	local best
	for _, p in ipairs(pages) do
		if not best or math.abs(p - state.page) < math.abs(best - state.page) then
			best = p
		end
	end
	return best
end

-- Score each page by the stretches of `line` it contains (longer stretches count for more). Best page or nil.
local function score_line(line)
	local score = {}
	for piece in strip_markup(line):gmatch("[^%p]+") do
		local n = normalize(piece)
		for _, p in ipairs(pages_with(n)) do
			score[p] = (score[p] or 0) + #n * #n
		end
	end
	local best
	for p, sc in pairs(score) do
		if not best or sc > score[best] or (sc == score[best] and math.abs(p - state.page) < math.abs(best - state.page)) then
			best = p
		end
	end
	return best
end

-- The page holding the text at the cursor, or nil when nothing there can be found on any page (code, math, a
-- line typed since the last save...). Tries, in order: the stretch of text the cursor is in (between punctuation),
-- the part of it before the cursor, the part after (these two settle a sentence split by a page break), the whole
-- line, then the lines above.
local function sync_page()
	local row, col = unpack(vim.api.nvim_win_get_cursor(0))
	local line = vim.api.nvim_buf_get_lines(0, row - 1, row, false)[1] or ""
	local clean = strip_markup(line)
	for s, piece, e in clean:gmatch("()([^%p]+)()") do
		if col + 1 >= s and col + 1 <= e then
			for _, cand in ipairs({ piece, clean:sub(s, col), clean:sub(col + 1, e - 1) }) do
				local hits = pages_with(normalize(cand))
				if #hits > 0 then
					return nearest(hits)
				end
			end
			break
		end
	end
	local lines = vim.api.nvim_buf_get_lines(0, math.max(0, row - 31), row, false)
	for i = #lines, 1, -1 do
		local p = score_line(lines[i])
		if p then
			return p
		end
	end
	return nil
end

local function follow_cursor()
	if not (config.sync and is_open() and state.texts) then
		return
	end
	if vim.fn.fnamemodify(vim.api.nvim_buf_get_name(0), ":p") ~= state.file then
		return
	end
	local p = sync_page()
	if not p or p == state.sync_page then
		return
	end
	state.sync_page = p
	if p ~= state.page then
		state.page = p
		show_page_number()
		M.render()
	end
end

-- Redraw when the part of the preview other floats leave uncovered changes (see visible_rects).
local function check_covered()
	if not is_open() or not state.shown then
		return
	end
	if rects_key(visible_rects()) .. "@" .. place_key() ~= state.band then
		draw()
	end
end

local function setup_autocmds()
	local grp = vim.api.nvim_create_augroup("VvPreview", { clear = true })
	-- Re-render when the source is saved (Typst live preview).
	vim.api.nvim_create_autocmd("BufWritePost", {
		group = grp,
		callback = function(ev)
			if state.watch then
				return -- `typst watch` sees the save itself.
			end
			if state.file and vim.fn.fnamemodify(ev.match, ":p") == state.file then
				compile(function()
					M.render()
					-- Text may have moved between pages: re-read it, then put the cursor's page up again.
					load_text(function()
						state.sync_page = nil
						follow_cursor()
					end)
				end)
			end
		end,
	})
	-- Follow the cursor, a moment after it stops (so holding j doesn't start a render per line).
	vim.api.nvim_create_autocmd({ "CursorMoved", "CursorMovedI" }, {
		group = grp,
		callback = function()
			if not (config.sync and state.texts) then
				return
			end
			state.timer = state.timer or vim.uv.new_timer()
			state.timer:stop()
			state.timer:start(150, 0, vim.schedule_wrap(follow_cursor))
		end,
	})
	-- Take the image down while another float covers it (see check_covered). Polled rather than driven by WinNew:
	-- which-key and noice open their windows with noautocmd, so no event says they appeared.
	state.cover_timer = state.cover_timer or vim.uv.new_timer()
	state.cover_timer:stop()
	state.cover_timer:start(100, 100, vim.schedule_wrap(check_covered))
	-- The preview is not a window to work in. A split can't be made unfocusable, so step back out of it.
	vim.api.nvim_create_autocmd("WinEnter", {
		group = grp,
		callback = function()
			if state.win and vim.api.nvim_get_current_win() == state.win then
				vim.cmd("wincmd p")
			end
		end,
	})
	-- Follow the terminal's size: place the float again for the new editor size. A font change shows up here too,
	-- so measure the cell again.
	vim.api.nvim_create_autocmd("VimResized", {
		group = grp,
		callback = function()
			term.forget_cell_size()
			resize_window()
		end,
	})
	-- Redraw when the preview's size really changed. WinResized also fires for other windows (which-key's menu
	-- resizes as you type), and a render for those would be wasted.
	vim.api.nvim_create_autocmd({ "VimResized", "WinResized" }, {
		group = grp,
		callback = function()
			if is_open() and state.shown and current_size_key() ~= state.size_key then
				show_page_number()
				M.render()
			end
		end,
	})
	-- Clear the image when the float is closed.
	vim.api.nvim_create_autocmd("WinClosed", {
		group = grp,
		callback = function(ev)
			if state.win and tonumber(ev.match) == state.win then
				term.clear(state.image_id)
				state.win = nil
				if state.cover_timer then
					state.cover_timer:stop()
				end
			end
		end,
	})
	-- Do not leave the image on the terminal on exit.
	vim.api.nvim_create_autocmd("VimLeavePre", {
		group = grp,
		callback = function()
			term.clear(state.image_id)
			stop_watch()
			if state.source and state.source ~= state.file then
				os.remove(state.source)
			end
		end,
	})
end

-- Open the preview (uses the current buffer's file if no argument is given).
function M.open(file)
	file = file
	if not file or file == "" then
		file = vim.api.nvim_buf_get_name(0)
	end
	if not file or file == "" then
		vim.notify("vv: no target file", vim.log.levels.WARN)
		return
	end
	file = vim.fn.fnamemodify(file, ":p")
	local ext = ext_of(file)
	if not SUPPORTED[ext] then
		vim.notify(string.format("vv: unsupported file (.%s). svg / typ / md / pdf only.", ext), vim.log.levels.WARN)
		return
	end

	if state.source and state.source ~= state.file then
		os.remove(state.source)
	end
	state.file, state.source = file, nil
	state.page = 1
	state.good_page = 1
	state.zoom = 100
	state.pages, state.texts, state.sync_page = nil, nil, nil
	state.band, state.shown, state.sent = "", false, -1

	if not is_open() then
		open_window()
		setup_autocmds()
	end
	show_page_number()
	local function after_compile()
		M.render()
		-- Text may have moved between pages: re-read it, then put the cursor's page up again.
		load_text(function()
			state.sync_page = nil
			follow_cursor()
		end)
	end
	stop_watch()
	if ext ~= "typ" or vim.fn.executable("typst") == 0 or not start_watch(after_compile) then
		compile(after_compile)
	end
end

function M.close()
	stop_watch()
	if state.cover_timer then
		state.cover_timer:stop()
	end
	term.clear(state.image_id)
	if is_open() then
		vim.api.nvim_win_close(state.win, true)
	end
	state.win = nil
	if state.source and state.source ~= state.file then
		os.remove(state.source)
	end
	state.file, state.source = nil, nil
end

function M.toggle()
	if is_open() then
		M.close()
	else
		M.open()
	end
end

function M.next_page()
	if state.pages and state.page >= state.pages then
		return
	end
	state.page = state.page + 1
	show_page_number()
	M.render()
end

function M.prev_page()
	if state.page > 1 then
		state.page = state.page - 1
		show_page_number()
		M.render()
	end
end

-- Move the preview to `position` ("right", "below", "left", "above"), or to the next one in that order.
function M.layout(position)
	if position and position ~= "" then
		if not SPLIT[position] then
			vim.notify("vv: position is right, left, above or below", vim.log.levels.WARN)
			return
		end
		config.position = position
	else
		local i = 1
		for k, p in ipairs(POSITIONS) do
			if p == config.position then
				i = k
			end
		end
		config.position = POSITIONS[i % #POSITIONS + 1]
	end
	if not is_open() then
		return
	end
	-- Reopen in the new place. The old window goes first, with state.win cleared so WinClosed leaves things be.
	local old = state.win
	state.win = nil
	term.clear(state.image_id)
	vim.api.nvim_win_close(old, true)
	open_window()
	setup_autocmds()
	state.band, state.sent = "", -1
	show_page_number()
	M.render()
end

-- Set the preview's share of the editor: "0.6" sets it, "+0.1" / "-0.1" change it.
function M.resize(arg)
	local n = tonumber(arg)
	if not n then
		vim.notify("vv: :VVSize 0.6 / +0.1 / -0.1", vim.log.levels.WARN)
		return
	end
	if arg:match("^[+-]") then
		config.size = config.size + n
	else
		config.size = n
	end
	config.size = math.min(0.9, math.max(0.1, config.size))
	resize_window()
end

-- Turn cursor following on or off (it starts as `config.sync`).
function M.toggle_sync()
	config.sync = not config.sync
	vim.notify("vv: follow cursor " .. (config.sync and "on" or "off"))
	if config.sync then
		state.sync_page = nil
		follow_cursor()
	end
end

function M.zoom_in()
	state.zoom = math.min(1600, math.floor(state.zoom * 3 / 2))
	M.render()
end

function M.zoom_out()
	state.zoom = math.max(100, math.floor(state.zoom * 2 / 3))
	M.render()
end

-- Manually redraw when the image has been erased or displaced by other rendering.
function M.refresh()
	M.render()
end

function M.setup(opts)
	config = vim.tbl_deep_extend("force", config, opts or {})
	if opts and opts.width and not opts.size then
		config.size = opts.width
	end
	local cmd = vim.api.nvim_create_user_command
	cmd("VV", function(a)
		M.open(a.args ~= "" and a.args or nil)
	end, { nargs = "?", complete = "file", desc = "vecview: open preview" })
	cmd("VVClose", M.close, { desc = "vecview: close preview" })
	cmd("VVToggle", M.toggle, { desc = "vecview: toggle preview" })
	cmd("VVNext", M.next_page, { desc = "vecview: next page" })
	cmd("VVPrev", M.prev_page, { desc = "vecview: previous page" })
	cmd("VVRefresh", M.refresh, { desc = "vecview: redraw" })
	cmd("VVSync", M.toggle_sync, { desc = "vecview: toggle following the cursor" })
	cmd("VVLayout", function(a)
		M.layout(a.args)
	end, {
		nargs = "?",
		complete = function()
			return { "right", "below", "left", "above" }
		end,
		desc = "vecview: move the preview (right / below / left / above, or the next one)",
	})
	cmd("VVSize", function(a)
		M.resize(a.args)
	end, { nargs = 1, desc = "vecview: the preview's share of the editor (0.6, +0.1, -0.1)" })
end

return M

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
	-- `:VVPane` opens vv in a new pane of the terminal multiplexer nvim runs in. "auto" picks it from the
	-- environment (herdr, tmux, zellij, WezTerm, kitty); or name one; or give a function(line) that opens a pane
	-- running the shell command `line` and returns true, or false and a reason.
	pane = "auto",
	pane_direction = "right", -- "right" or "below"
	pane_ratio = 0.5, -- The new pane's share, where the multiplexer takes one.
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

-- A `typst watch` belongs to a job: the preview (`state`) or the vv in another pane being followed (`remote`).
-- The job holds the process (`watch`), the PDF it writes (`watch_out`) and whether a compile is under way.
local function stop_watch(job)
	if job.watch then
		pcall(function()
			job.watch:kill(15)
		end)
		job.watch = nil
	end
	if job.watch_out then
		os.remove(job.watch_out)
		job.watch_out = nil
	end
	job.compiling = false
end

-- For a Typst file, keep `typst watch` running instead of compiling afresh on every save. typst then recompiles
-- only what changed, whenever a file the document uses is saved (an included chapter, a figure too): about 50 ms
-- for a deck full of photos where a fresh `typst compile` takes about 550, most of it reloading fonts and images.
-- It writes a temporary PDF; `on_compiled(pdf)` runs after every successful compile. Returns false when typst
-- can't be started (then the caller falls back to `compile`).
local function start_watch(job, file, on_compiled)
	stop_watch(job)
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
			job.compiling, failed = false, false
			on_compiled(out)
		elseif line:find("compiled with errors", 1, true) then
			job.compiling, failed, errors = false, true, {}
			vim.defer_fn(function()
				if failed and #errors > 0 then
					vim.notify("typst:\n" .. table.concat(errors, "\n"), vim.log.levels.ERROR)
				end
				failed = false
			end, 200)
		elseif line:find("compiling", 1, true) then
			job.compiling, failed = true, false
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
				if job.watch_out ~= out then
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
	job.watch, job.watch_out = proc, out
	return true
end

-- Every page's text of the PDF `source`, normalized, via `vv --text` (pages end with a form feed); `cb(texts)` gets
-- it, on the main loop. Nothing is called when it fails (a compile error while typing keeps the previous text).
local function read_texts(source, cb)
	vim.system({ config.vv, "--text", source }, { text = true }, function(res)
		vim.schedule(function()
			if res.code ~= 0 then
				if (res.stderr or ""):find("--text", 1, true) and not state.warned_old then
					state.warned_old = true
					vim.notify("vv: this vv has no --text (0.5.0+); pages will not follow the cursor", vim.log.levels.WARN)
				end
				return
			end
			local texts = {}
			for page in (res.stdout or ""):gmatch("([^\f]*)\f") do
				texts[#texts + 1] = normalize(page)
			end
			if #texts > 0 then
				cb(texts)
			end
		end)
	end)
end

-- Read the preview's pages' text. Gives the page count too.
local function load_text(on_done)
	local file, source = state.file, state.source
	if not file or not source then
		return
	end
	if not SYNCABLE[ext_of(file)] and ext_of(file) ~= "pdf" then
		state.pages, state.texts = 1, nil -- SVG: always one page, no text.
		return on_done and on_done()
	end
	read_texts(source, function(texts)
		if state.file ~= file then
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

-- Pages of `texts` whose text contains `s` (already normalized). Too short to tell pages apart → none.
local function pages_with(texts, s)
	local out = {}
	if #s < 6 then
		return out
	end
	for p, text in ipairs(texts) do
		if text:find(s, 1, true) then
			out[#out + 1] = p
		end
	end
	return out
end

-- Of several candidate pages, the one nearest to the page shown (so a phrase that repeats doesn't jump far).
local function nearest(pages, current)
	local best
	for _, p in ipairs(pages) do
		if not best or math.abs(p - current) < math.abs(best - current) then
			best = p
		end
	end
	return best
end

-- Score each page by the stretches of `line` it contains (longer stretches count for more). Best page or nil.
local function score_line(texts, current, line)
	local score = {}
	for piece in strip_markup(line):gmatch("[^%p]+") do
		local n = normalize(piece)
		for _, p in ipairs(pages_with(texts, n)) do
			score[p] = (score[p] or 0) + #n * #n
		end
	end
	local best
	for p, sc in pairs(score) do
		if not best or sc > score[best] or (sc == score[best] and math.abs(p - current) < math.abs(best - current)) then
			best = p
		end
	end
	return best
end

-- The page holding the text at the cursor, or nil when nothing there can be found on any page (code, math, a
-- line typed since the last save...). Tries, in order: the stretch of text the cursor is in (between punctuation),
-- the part of it before the cursor, the part after (these two settle a sentence split by a page break), the whole
-- line, then the lines above. `texts` are the pages' text, `current` the page shown now.
local function sync_page(texts, current)
	local row, col = unpack(vim.api.nvim_win_get_cursor(0))
	local line = vim.api.nvim_buf_get_lines(0, row - 1, row, false)[1] or ""
	local clean = strip_markup(line)
	for s, piece, e in clean:gmatch("()([^%p]+)()") do
		if col + 1 >= s and col + 1 <= e then
			for _, cand in ipairs({ piece, clean:sub(s, col), clean:sub(col + 1, e - 1) }) do
				local hits = pages_with(texts, normalize(cand))
				if #hits > 0 then
					return nearest(hits, current)
				end
			end
			break
		end
	end
	local lines = vim.api.nvim_buf_get_lines(0, math.max(0, row - 31), row, false)
	for i = #lines, 1, -1 do
		local p = score_line(texts, current, lines[i])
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
	local p = sync_page(state.texts, state.page)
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

-- ---------------------------------------------------------------------------------------------------------------
-- Following a vv in another pane or window.
--
-- An interactive vv listens on a socket named after the file it shows (vv's src/control.rs), so a vv started by hand
-- in any terminal, multiplexer pane or window can be found from the file alone. While one shows the file being
-- edited, or the PDF of the same name beside it, the cursor's page is sent to it as `page N`. A vv started with
-- --no-follow opens no socket and is left alone.
--
-- The page is found as for the preview, by matching text:
--   * a vv showing the source (doc.typ / doc.md): against a PDF compiled by our own `typst watch` (Typst) or once
--     per save (Markdown), since vv's own compile makes SVG, which has no text;
--   * a vv showing doc.pdf: against that PDF itself, re-read whenever it changes. Its pages are then the ones that
--     vv shows even when the PDF is older than the source or made some other way, and a PDF that has nothing to
--     do with the source simply never matches.

-- The vvs being followed, by socket: { sock, kind = "source" | "pdf", file, texts, page, sync_page, mtime }, plus
-- the fields of a `typst watch` job for a source.
local remotes = {}

-- FNV-1a, 32 bits, as vv computes it: 0x01000193 = 2^24 + 403, which keeps every product exact in a double.
local function fnv1a32(str)
	local h = 0x811c9dc5
	for i = 1, #str do
		h = bit.bxor(h, str:byte(i)) % 4294967296
		h = (bit.lshift(h, 24) % 4294967296 + h * 403) % 4294967296
	end
	return h
end

local WINDOWS = vim.fn.has("win32") == 1

-- The socket a vv showing `file` (a real path) listens on: on Windows a named pipe.
local function socket_path(file)
	if WINDOWS then
		return string.format("\\\\.\\pipe\\vecview-%s-%08x", vim.env.USERNAME or "user", fnv1a32(file))
	end
	local dir
	local run = vim.env.XDG_RUNTIME_DIR
	if run and run ~= "" then
		dir = run .. "/vecview"
	else
		dir = (vim.env.TMPDIR or "/tmp"):gsub("/+$", "") .. "/vecview-" .. (vim.env.USER or "user")
	end
	return string.format("%s/%08x.sock", dir, fnv1a32(file))
end

-- Whether a vv is listening on `sock`. A socket file can outlive its vv (one killed with SIGKILL, or an older vv
-- killed by any signal); one nobody listens on is removed here. A Windows pipe goes away with its vv.
local function alive(sock)
	if not WINDOWS and not vim.uv.fs_stat(sock) then
		return false
	end
	local ok, ch = pcall(vim.fn.sockconnect, "pipe", sock)
	if ok and type(ch) == "number" and ch > 0 then
		vim.fn.chanclose(ch)
		return true
	end
	if not WINDOWS then
		os.remove(sock)
	end
	return false
end

-- Whether there may be a vv on `sock`: the socket file is there (cheap, for every cursor move); on Windows, where a
-- pipe has no file, whether one answers.
local function present(sock)
	if WINDOWS then
		return alive(sock)
	end
	return vim.uv.fs_stat(sock) ~= nil
end

local stop_remote

local function send(sock, msg)
	local pipe = vim.uv.new_pipe(false)
	pipe:connect(sock, function(err)
		if err then
			pipe:close()
			-- Nobody listens: the vv was killed and left its socket behind.
			vim.schedule(function()
				if not alive(sock) then
					stop_remote(sock)
				end
			end)
			return
		end
		pipe:write(msg, function()
			pipe:close()
		end)
	end)
end

local function mtime_of(file)
	local st = vim.uv.fs_stat(file)
	return st and (st.mtime.sec .. "." .. st.mtime.nsec)
end

stop_remote = function(sock)
	local r = remotes[sock]
	if r then
		stop_watch(r)
		remotes[sock] = nil
	end
end

local function stop_all_remotes()
	for sock in pairs(remotes) do
		stop_remote(sock)
	end
end

local follow_remote

-- Read the text of a followed PDF, noting its mtime only once the read worked (a PDF caught half written is read
-- again at the next check).
local function read_remote_pdf(r)
	local m = mtime_of(r.file)
	read_texts(r.file, function(texts)
		if remotes[r.sock] ~= r then
			return
		end
		r.texts, r.sync_page, r.mtime = texts, nil, m
		follow_remote()
	end)
end

-- Start following the vv on `sock`, which shows `file` (a source to compile, or a PDF to read).
local function start_remote(sock, kind, file)
	local page = remotes[sock] and remotes[sock].page or 1 -- Kept when restarting for the same vv.
	stop_remote(sock)
	local r = { sock = sock, kind = kind, file = file, page = page }
	remotes[sock] = r
	if kind == "pdf" then
		r.mtime = "" -- Not read yet.
		return read_remote_pdf(r)
	end
	local function got(pdf)
		read_texts(pdf, function(texts)
			if remotes[sock] == r then
				r.texts, r.sync_page = texts, nil
				follow_remote()
			end
		end)
	end
	if ext_of(file) == "typ" and vim.fn.executable("typst") == 1 and start_watch(r, file, got) then
		return
	end
	local out = vim.fn.tempname() .. ".pdf"
	r.watch_out = out
	vim.system({ config.vv, "--pdf", file, "-o", out }, { text = true }, function(res)
		vim.schedule(function()
			if remotes[sock] == r and res.code == 0 then
				got(out)
			end
		end)
	end)
end

-- Send the cursor's page to every vv showing the current buffer's file or its PDF.
follow_remote = function()
	if not config.sync then
		return
	end
	local name = vim.api.nvim_buf_get_name(0)
	if name == "" or not SYNCABLE[ext_of(name)] then
		return
	end
	local file = vim.uv.fs_realpath(name)
	if not file then
		return
	end
	local targets = { [socket_path(file)] = { "source", file } }
	local pdf = vim.uv.fs_realpath((file:gsub("%.[^./]+$", "")) .. ".pdf")
	if pdf then
		targets[socket_path(pdf)] = { "pdf", pdf }
	end
	-- Those for a file no longer being edited stop (their typst watch with them).
	for sock in pairs(remotes) do
		if not targets[sock] then
			stop_remote(sock)
		end
	end
	for sock, t in pairs(targets) do
		local kind, target = t[1], t[2]
		local r = remotes[sock]
		if not present(sock) then
			stop_remote(sock) -- No vv there, or it quit.
		elseif not r or r.file ~= target then
			if alive(sock) then
				start_remote(sock, kind, target)
			end
		else
			if kind == "pdf" and r.mtime ~= "" and mtime_of(target) ~= r.mtime then
				r.mtime = "" -- Being read.
				read_remote_pdf(r)
			end
			if r.texts then
				local p = sync_page(r.texts, r.page)
				if p and p ~= r.sync_page then
					r.sync_page, r.page = p, p
					send(sock, "page " .. p .. "\n")
				end
			end
		end
	end
end

-- ---------------------------------------------------------------------------------------------------------------
-- Opening vv in a pane beside nvim (`:VVPane`).
--
-- Each multiplexer has its own command for a new pane. Where one can, the pane gets a shell and `vv <file>` is typed
-- into it, so the user's shell setup applies (a `vv` wrapper function, its environment). The focus stays in nvim.

-- vim.system, not vim.fn.system: the latter refuses Windows' app aliases (wt.exe is a 0-byte link into the
-- Store app) as "not executable".
local function run(cmd)
	local ok, res = pcall(function()
		return vim.system(cmd, { text = true }):wait()
	end)
	if not ok then
		return false, tostring(res)
	end
	return res.code == 0, vim.trim((res.stdout or "") .. (res.code ~= 0 and res.stderr or ""))
end

local PANES = {}

PANES.herdr = function(line)
	local split = { "herdr", "pane", "split" }
	if vim.env.HERDR_PANE_ID then
		vim.list_extend(split, { "--pane", vim.env.HERDR_PANE_ID })
	end
	vim.list_extend(split, {
		"--direction",
		config.pane_direction == "below" and "down" or "right",
		"--ratio",
		tostring(config.pane_ratio),
		"--cwd",
		vim.fn.getcwd(),
		"--no-focus",
	})
	local ok, out = run(split)
	if not ok then
		return false, out
	end
	local okj, res = pcall(vim.json.decode, out)
	local id = okj and res and res.result and res.result.pane and res.result.pane.pane_id
	if not id then
		return false, "no pane id in herdr's reply"
	end
	-- herdr's shell isn't reading yet right after the split; text sent at once would sit at the prompt unrun.
	vim.defer_fn(function()
		local okr, err = run({ "herdr", "pane", "run", id, line })
		if not okr then
			vim.notify("vv: herdr pane run: " .. err, vim.log.levels.ERROR)
		end
	end, 400)
	return true
end

PANES.tmux = function(line)
	local split = { "tmux", "split-window", "-d", "-P", "-F", "#{pane_id}" }
	if vim.env.TMUX_PANE then
		vim.list_extend(split, { "-t", vim.env.TMUX_PANE })
	end
	vim.list_extend(split, {
		config.pane_direction == "below" and "-v" or "-h",
		"-l",
		math.floor(config.pane_ratio * 100) .. "%",
		"-c",
		vim.fn.getcwd(),
	})
	local ok, id = run(split)
	if not ok then
		return false, id
	end
	-- Typed input waits in the pane's terminal until its shell reads it.
	return run({ "tmux", "send-keys", "-t", id, line, "Enter" })
end

PANES.wezterm = function(line)
	local split = { "wezterm", "cli", "split-pane", config.pane_direction == "below" and "--bottom" or "--right" }
	vim.list_extend(split, { "--percent", tostring(math.floor(config.pane_ratio * 100)), "--cwd", vim.fn.getcwd() })
	if vim.env.WEZTERM_PANE then
		vim.list_extend(split, { "--pane-id", vim.env.WEZTERM_PANE })
	end
	local ok, id = run(split)
	if not ok then
		return false, id
	end
	ok = run({ "wezterm", "cli", "send-text", "--pane-id", id, "--no-paste", line .. "\r" })
	if vim.env.WEZTERM_PANE then
		run({ "wezterm", "cli", "activate-pane", "--pane-id", vim.env.WEZTERM_PANE })
	end
	return ok
end

PANES.kitty = function(line)
	-- Needs kitty's remote control (allow_remote_control in kitty.conf).
	local ok, id = run({
		"kitty",
		"@",
		"launch",
		"--location",
		config.pane_direction == "below" and "hsplit" or "vsplit",
		"--keep-focus",
		"--cwd",
		vim.fn.getcwd(),
	})
	if not ok then
		return false, id .. " (kitty needs allow_remote_control)"
	end
	return run({ "kitty", "@", "send-text", "--match", "id:" .. id, line .. "\r" })
end

PANES.wt = function(line)
	-- Windows Terminal runs a command directly in the new pane, and gives the focus to it: hand it back.
	-- `;` separates wt's own commands, so it may not appear in the line.
	if line:find(";", 1, true) then
		return false, "Windows Terminal can't take a path with ';'"
	end
	local ok, err = run({
		"wt",
		"-w",
		"0",
		"split-pane",
		config.pane_direction == "below" and "-H" or "-V",
		"-s",
		tostring(config.pane_ratio),
		"-d",
		vim.fn.getcwd(),
		vim.o.shell,
		WINDOWS and "/k" or "-ic",
		line,
	})
	if not ok then
		return false, err
	end
	vim.defer_fn(function()
		run({ "wt", "-w", "0", "move-focus", "previous" })
	end, 300)
	return true
end

PANES.zellij = function(line)
	-- zellij runs a command directly rather than typing it into a shell.
	return run({
		"zellij",
		"run",
		"--direction",
		config.pane_direction == "below" and "down" or "right",
		"--cwd",
		vim.fn.getcwd(),
		"--",
		vim.o.shell,
		"-ic",
		line,
	})
end

-- Process names of the multiplexers, as /proc/<pid>/comm shows them.
local ANCESTORS = {
	{ "^tmux", "tmux" }, -- "tmux: server"
	{ "^herdr", "herdr" },
	{ "^zellij", "zellij" },
	{ "^wezterm", "wezterm" }, -- "wezterm-gui", "wezterm-mux-server"
	{ "^kitty$", "kitty" },
}

-- The multiplexer nvim runs in: the nearest one among its ancestor processes. The environment can't tell, since
-- it is inherited inward: a tmux started inside herdr still carries HERDR_ENV, and opening "the herdr pane" from
-- there would split a pane of the outer herdr session. Without /proc (macOS), the environment is all there is.
local function detect_pane()
	local pid = vim.fn.getpid()
	for _ = 1, 64 do
		local f = io.open("/proc/" .. pid .. "/stat")
		if not f then
			break
		end
		local stat = f:read("*l") or ""
		f:close()
		local comm, ppid = stat:match("^%d+ %((.*)%) %S+ (%d+)")
		if not comm then
			break
		end
		for _, a in ipairs(ANCESTORS) do
			if comm:find(a[1]) then
				return a[2]
			end
		end
		pid = tonumber(ppid)
		if not pid or pid <= 1 then
			return nil
		end
	end
	if vim.env.TMUX then
		return "tmux"
	elseif vim.env.ZELLIJ then
		return "zellij"
	elseif vim.env.HERDR_PANE_ID then
		return "herdr"
	elseif vim.env.WEZTERM_PANE then
		return "wezterm"
	elseif vim.env.KITTY_WINDOW_ID then
		return "kitty"
	elseif vim.env.WT_SESSION then
		return "wt"
	end
end

-- Open vv on `arg` in a new pane: a file, "pdf" for the PDF of the same name as the current buffer, or nothing for
-- the current buffer's file. `no_follow` starts it with --no-follow. When a vv already shows that file, none is
-- opened; it is just brought to the cursor's page.
function M.pane(arg, no_follow)
	local name = vim.api.nvim_buf_get_name(0)
	local file
	if arg == "pdf" then
		file = name ~= "" and (name:gsub("%.[^./]+$", "") .. ".pdf") or nil
	elseif arg and arg ~= "" then
		file = vim.fn.fnamemodify(vim.fn.expand(arg), ":p")
	else
		file = name
	end
	file = file and vim.uv.fs_realpath(file)
	if not file then
		vim.notify("vv: no such file" .. (arg == "pdf" and " (no PDF of that name yet)" or ""), vim.log.levels.WARN)
		return
	end
	if not no_follow and alive(socket_path(file)) then
		vim.notify("vv: already open in a pane", vim.log.levels.INFO)
		for _, r in pairs(remotes) do
			r.sync_page = nil
		end
		follow_remote()
		return
	end
	local line = "vv " .. (no_follow and "--no-follow " or "") .. vim.fn.shellescape(file)
	local how = config.pane
	if how == "auto" then
		how = detect_pane()
	end
	local open = type(how) == "function" and how or PANES[how or ""]
	if not open then
		vim.notify("vv: no terminal multiplexer found (set `pane` in the options)", vim.log.levels.WARN)
		return
	end
	local ok, err = open(line)
	if not ok then
		vim.notify("vv: could not open a pane: " .. tostring(err or ""), vim.log.levels.ERROR)
		return
	end
	-- Bring it to the cursor's page once it is up and listening.
	for _, ms in ipairs({ 1500, 3000 }) do
		vim.defer_fn(function()
			for _, r in pairs(remotes) do
				r.sync_page = nil
			end
			follow_remote()
		end, ms)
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
			stop_watch(state)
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
	local function watched(out)
		state.source = out
		after_compile()
	end
	stop_watch(state)
	if ext ~= "typ" or vim.fn.executable("typst") == 0 or not start_watch(state, file, watched) then
		compile(after_compile)
	end
end

function M.close()
	stop_watch(state)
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
		for _, r in pairs(remotes) do
			r.sync_page = nil
		end
		follow_cursor()
		follow_remote()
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

-- Watch for a vv in another pane: on entering a buffer, a moment after the cursor stops, and (for Markdown, which
-- has no typst watch) after a save.
local function setup_follow()
	local grp = vim.api.nvim_create_augroup("VvFollow", { clear = true })
	local timer = vim.uv.new_timer()
	vim.api.nvim_create_autocmd({ "BufEnter", "CursorMoved", "CursorMovedI" }, {
		group = grp,
		callback = function()
			timer:stop()
			timer:start(150, 0, vim.schedule_wrap(follow_remote))
		end,
	})
	vim.api.nvim_create_autocmd("BufWritePost", {
		group = grp,
		callback = function(ev)
			local file = vim.uv.fs_realpath(ev.match)
			for sock, r in pairs(remotes) do
				if r.kind == "source" and not r.watch and r.file == file then
					start_remote(sock, "source", file)
				end
			end
		end,
	})
	vim.api.nvim_create_autocmd("VimLeavePre", { group = grp, callback = stop_all_remotes })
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
	setup_follow()
	cmd("VVPane", function(a)
		M.pane(a.args, a.bang)
	end, {
		nargs = "?",
		bang = true,
		complete = function(lead)
			return vim.list_extend({ "pdf" }, vim.fn.getcompletion(lead, "file"))
		end,
		desc = "vecview: open vv in a pane beside nvim (pdf: the PDF of the same name; !: --no-follow)",
	})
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

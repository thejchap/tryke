-- Reads Tryke output with neotest-tryke's own parser and prints what it shows.
-- Used by crates/tryke/tests/fuzz_editors.rs:
--
--   nvim --headless --clean -l neovim.lua <plugin directory> <output file>

local plugin, output = arg[1], arg[2]
package.path = plugin .. "/lua/?.lua;" .. package.path
local results = require("neotest-tryke.results")

local file = assert(io.open(output, "rb"))
local content = file:read("*a")
file:close()

local root = "/project"
local ok, parsed = pcall(results.parse_output, content, root)

local shown = vim.empty_dict()
if ok then
  for id, result in pairs(parsed) do
    shown[id:sub(#root + 2)] = result.status
  end
end
io.stdout:write(vim.json.encode({ shown = shown, error = not ok and tostring(parsed) or nil }))

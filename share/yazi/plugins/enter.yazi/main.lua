--- @sync entry
-- Enter goes into a folder and opens a file. Yazi's own Enter would open a folder with the viewer.
-- The idea is from smart-enter in https://github.com/yazi-rs/plugins (MIT).
return {
	entry = function()
		local h = cx.active.current.hovered
		ya.emit(h and h.cha.is_dir and "enter" or "open", { hovered = true })
	end,
}

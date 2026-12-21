phi.register_extension({ name = "custom-editor-border-color" })

local colors = {
  off = "#505050",
  minimal = "#505050",
  low = "#505050",
  medium = "#81a2be",
  high = "#86AF80",
  xhigh = "#E8AE5B",
  max = "#E8AE5B",
}

phi.register_editor_border_color(function(thinking_level)
  return colors[thinking_level]
end)

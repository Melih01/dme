# Writes the static collision shapes of a scene to the level file the simulation reads.
#
# Copy this script into your Godot project (e.g. res://addons/sim/export_colliders.gd) and run:
#
#   godot --headless --path <your-godot-project> --script res://addons/sim/export_colliders.gd -- res://level.tscn out.level
#
# CollisionShape3D nodes under a StaticBody3D are visited in scene order (depth first);
# the order is part of the simulation. Supported shapes: BoxShape3D, SphereShape3D, CapsuleShape3D,
# ConvexPolygonShape3D (convex hull) and ConcavePolygonShape3D (triangle mesh; static geometry only).
# Scaled nodes and other shapes are errors: a silently skipped collider would mean the world shown
# in the editor and the world the simulation knows have diverged.
#
# Format definition: crates/sim-physics/src/level.rs
extends SceneTree

var _lines: PackedStringArray = []
var _errors: PackedStringArray = []
var _count := 0


func _initialize() -> void:
	var args := OS.get_cmdline_user_args()
	if args.size() != 2:
		printerr("usage: -- <scene.tscn> <out.level>")
		quit(2)
		return
	var packed: PackedScene = load(args[0])
	if packed == null:
		printerr("failed to load scene: %s" % args[0])
		quit(2)
		return
	var scene := packed.instantiate()
	_lines.append("# Generated from scene %s by export_colliders.gd; do not edit by hand." % args[0])
	_lines.append("level 1")
	_walk(scene, Transform3D.IDENTITY)
	scene.free()
	if not _errors.is_empty():
		for e in _errors:
			printerr("ERROR: %s" % e)
		quit(1)
		return
	var file := FileAccess.open(args[1], FileAccess.WRITE)
	if file == null:
		printerr("failed to write: %s" % args[1])
		quit(2)
		return
	file.store_string("\n".join(_lines) + "\n")
	file.close()
	print("EXPORT OK: %d collider -> %s" % [_count, args[1]])
	quit(0)


# While the script runs the scene is not in the tree, so `global_transform` cannot be used;
# the world transform is accumulated by multiplying local transforms.
func _walk(node: Node, parent: Transform3D) -> void:
	var world := parent
	if node is Node3D:
		world = parent * node.transform
	if node is CollisionShape3D and node.get_parent() is StaticBody3D and not node.disabled:
		_export(node, world)
	for child in node.get_children():
		_walk(child, world)


func _num(v: float) -> String:
	# Seven decimal places are enough for float32 values at level scale (|v| < 1000).
	var s := "%.7f" % v
	s = s.rstrip("0").rstrip(".")
	return "0" if s == "-0" or s.is_empty() else s


func _export(node: CollisionShape3D, t: Transform3D) -> void:
	_count += 1
	var scale := t.basis.get_scale()
	if not scale.is_equal_approx(Vector3.ONE):
		_errors.append("%s: scaled colliders are not supported (scale %s); change the shape size instead" % [node.name, scale])
		return
	var q := t.basis.get_rotation_quaternion().normalized()
	var head := "%s %s %s  %s %s %s %s" % [
		_num(t.origin.x), _num(t.origin.y), _num(t.origin.z),
		_num(q.x), _num(q.y), _num(q.z), _num(q.w),
	]
	var shape := node.shape
	if shape is BoxShape3D:
		var h: Vector3 = shape.size * 0.5
		_lines.append("box %s  %s %s %s" % [head, _num(h.x), _num(h.y), _num(h.z)])
	elif shape is SphereShape3D:
		_lines.append("sphere %s  %s" % [head, _num(shape.radius)])
	elif shape is CapsuleShape3D:
		# In Godot the height includes the hemispheres; the simulation wants the distance between hemisphere centers.
		var half: float = maxf(shape.height * 0.5 - shape.radius, 0.0)
		_lines.append("capsule %s  %s %s" % [head, _num(half), _num(shape.radius)])
	elif shape is ConvexPolygonShape3D:
		var points: PackedVector3Array = shape.points
		if points.size() < 4:
			_errors.append("%s: convex shape needs at least 4 points" % node.name)
			return
		_lines.append("convex %s  %d" % [head, points.size()])
		for p in points:
			_lines.append("p %s %s %s" % [_num(p.x), _num(p.y), _num(p.z)])
	elif shape is ConcavePolygonShape3D:
		# get_faces(): every three points form a triangle.
		var faces: PackedVector3Array = shape.get_faces()
		if faces.is_empty() or faces.size() % 3 != 0:
			_errors.append("%s: triangle mesh is empty or malformed" % node.name)
			return
		@warning_ignore("integer_division")
		_lines.append("mesh %s  %d" % [head, faces.size() / 3])
		for i in range(0, faces.size(), 3):
			var row := "tri"
			for k in 3:
				var v := faces[i + k]
				row += " %s %s %s" % [_num(v.x), _num(v.y), _num(v.z)]
			_lines.append(row)
	else:
		var kind := "none" if shape == null else shape.get_class()
		_errors.append("%s: unsupported shape (%s)" % [node.name, kind])

import 'package:flutter/material.dart';

/// A fixed-weight Tabler glyph with a stroke for unread Messages rows.
class ConversationRowIcon extends StatelessWidget {
  const ConversationRowIcon({
    super.key,
    required this.glyph,
    required this.size,
    required this.color,
    required this.emphasized,
    this.iconKey,
  });

  final IconData glyph;
  final double size;
  final Color color;
  final bool emphasized;
  final Key? iconKey;

  @override
  Widget build(BuildContext context) {
    final icon = Icon(glyph, key: iconKey, size: size, color: color);
    if (!emphasized) return icon;
    return Stack(
      alignment: Alignment.center,
      children: [
        ExcludeSemantics(
          child: RichText(
            text: TextSpan(
              text: String.fromCharCode(glyph.codePoint),
              style: TextStyle(
                inherit: false,
                fontFamily: glyph.fontFamily,
                package: glyph.fontPackage,
                fontSize: size,
                height: 1,
                leadingDistribution: TextLeadingDistribution.even,
                foreground: Paint()
                  ..color = color
                  ..style = PaintingStyle.stroke
                  ..strokeJoin = StrokeJoin.round
                  ..strokeWidth = 0.5,
              ),
            ),
          ),
        ),
        icon,
      ],
    );
  }
}

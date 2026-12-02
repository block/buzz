import 'package:flutter/foundation.dart';

import '../../shared/theme/grid.dart';

const composerHorizontalGutter = Grid.twelve;
double get closedComposerExtraInset =>
    (defaultTargetPlatform == TargetPlatform.iOS ||
        defaultTargetPlatform == TargetPlatform.android)
    ? 2 * Grid.twelve
    : 0;

double get collapsedComposerWidthFactor =>
    (defaultTargetPlatform == TargetPlatform.iOS ||
        defaultTargetPlatform == TargetPlatform.android)
    ? 1.0
    : 0.85;

double get messageListHorizontalGutter =>
    defaultTargetPlatform == TargetPlatform.iOS
    ? composerHorizontalGutter
    : Grid.gutter;

/// Width of the resting composer surface within its full-width dock.
double collapsedComposerWidth(double availableWidth) =>
    (availableWidth - (composerHorizontalGutter + closedComposerExtraInset) * 2)
        .clamp(0.0, double.infinity) *
    collapsedComposerWidthFactor;

/// Maximum conversation title width, relative to the resting composer.
double conversationTitleMaxWidth(double availableWidth) =>
    collapsedComposerWidth(availableWidth) * 2 / 3;
